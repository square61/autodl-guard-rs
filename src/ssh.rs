//! SSH 探测(russh) —— 对应 Python watchdog 的 paramiko 探针
use serde_json::Value;
use std::sync::OnceLock;

const SERVICE_RE: &str = "jupyter|ipykernel|tensorboard|/init/|code-server|sshd";

fn probe_script() -> String {
    format!(r#"
NA=$(ls /dev/nvidia0 /dev/nvidiactl 2>/dev/null | wc -l)
echo "NA=$NA"
if [ "$NA" -gt 0 ]; then
  timeout 10 nvidia-smi --query-gpu=utilization.gpu,memory.used --format=csv,noheader 2>/dev/null
  FD=0; for p in /proc/[0-9]*/fd; do readlink "$p"/* 2>/dev/null | grep -q nvidia && FD=$((FD+1)); done
  echo "FD=$FD"
fi
echo "---"
PY=$(ps -eo args --no-headers 2>/dev/null | grep -E '[p]ython|[t]orchrun' | grep -vE '@SVC@' | wc -l)
echo "PY=$PY"
LD=$(cut -d' ' -f1 /proc/loadavg 2>/dev/null || echo 0)
NC=$(nproc 2>/dev/null || echo 0)
echo "LD=$LD"
echo "NC=$NC"
"#).replace("@SVC@", SERVICE_RE)
}

struct ClientHandler;

#[async_trait::async_trait]
impl russh::client::Handler for ClientHandler {
    type Error = russh::Error;

    async fn check_server_key(
        &mut self,
        _server_public_key: &russh_keys::key::PublicKey,
    ) -> Result<bool, Self::Error> {
        Ok(true) // 与 paramiko AutoAddPolicy 一致: 接受任何主机密钥
    }
}

fn runtime() -> &'static tokio::runtime::Runtime {
    static RT: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
    RT.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap()
    })
}

/// 探测结果: ok=false 表示检查失败(不确定, 不能据此关机)
#[derive(Debug, Clone, PartialEq)]
pub struct Probe {
    pub ok: bool,
    /// 真正占用 GPU(有进程打开 nvidia 设备 / 利用率或显存超阈值)
    pub gpu_busy: bool,
    /// 只有 CPU 侧任务(python 进程或 CPU 满载), 没有 GPU 证据
    pub cpu_busy: bool,
    pub detail: String,
}

impl Probe {
    pub fn unknown(detail: impl Into<String>) -> Self {
        Probe {
            ok: false,
            gpu_busy: false,
            cpu_busy: false,
            detail: detail.into(),
        }
    }
    pub fn busy(&self) -> bool {
        self.gpu_busy || self.cpu_busy
    }
}

/// 返回 (busy, detail); busy=None 表示检查失败(不确定)
pub fn probe(
    host: &str,
    port: u16,
    password: &str,
    util_thr: f64,
    mem_thr: f64,
) -> (Option<bool>, String) {
    let p = probe_full(host, port, password, util_thr, mem_thr);
    (if p.ok { Some(p.busy()) } else { None }, p.detail)
}

pub fn probe_full(host: &str, port: u16, password: &str, util_thr: f64, mem_thr: f64) -> Probe {
    // 整体超时: 单台连不上不能拖住整轮巡检(否则其他实例永远等不到自动关机)
    let fut = async move { ssh_exec(host, port, password, &probe_script()).await };
    match runtime().block_on(async move {
        tokio::time::timeout(std::time::Duration::from_secs(30), fut).await
    }) {
        Err(_) => Probe::unknown("SSH超时(30s)"),
        Ok(Err(ex)) => Probe::unknown(format!(
            "SSH失败: {}",
            ex.chars().take(100).collect::<String>()
        )),
        Ok(Ok(text)) => parse_probe_full(&text, util_thr, mem_thr),
    }
}

/// 供测试工具在实例上执行命令
pub fn exec(host: &str, port: u16, password: &str, cmd: &str) -> Result<String, String> {
    exec_timeout(host, port, password, cmd, 600)
}

/// 带超时与输出上限的远程命令执行(供内置 SSH 快捷终端与本地 API 调用)
pub fn exec_timeout(
    host: &str,
    port: u16,
    password: &str,
    cmd: &str,
    timeout_secs: u64,
) -> Result<String, String> {
    let secs = timeout_secs.clamp(2, 600);
    let fut = async move { ssh_exec_capped(host, port, password, cmd, 256 * 1024).await };
    runtime().block_on(async move {
        tokio::time::timeout(std::time::Duration::from_secs(secs), fut)
            .await
            .map_err(|_| format!("SSH命令超时({}s)", secs))?
    })
}

async fn ssh_exec(host: &str, port: u16, password: &str, cmd: &str) -> Result<String, String> {
    ssh_exec_capped(host, port, password, cmd, 512 * 1024).await
}

async fn ssh_exec_capped(
    host: &str,
    port: u16,
    password: &str,
    cmd: &str,
    max_bytes: usize,
) -> Result<String, String> {
    let config = std::sync::Arc::new(russh::client::Config::default());
    let mut sess = russh::client::connect(config, (host, port), ClientHandler)
        .await
        .map_err(|e| e.to_string())?;
    let authed = sess
        .authenticate_password("root", password)
        .await
        .map_err(|e| e.to_string())?;
    if !authed {
        return Err("密码认证失败".into());
    }
    let mut ch = sess
        .channel_open_session()
        .await
        .map_err(|e| e.to_string())?;
    ch.exec(true, cmd).await.map_err(|e| e.to_string())?;
    let mut out: Vec<u8> = Vec::new();
    let mut truncated = false;
    loop {
        match ch.wait().await {
            Some(russh::ChannelMsg::Data { ref data })
            | Some(russh::ChannelMsg::ExtendedData { ref data, .. }) => {
                let remain = max_bytes.saturating_sub(out.len());
                if data.len() <= remain {
                    out.extend_from_slice(data);
                } else {
                    if remain > 0 {
                        out.extend_from_slice(&data[..remain]);
                    }
                    truncated = true;
                    break;
                }
            }
            Some(russh::ChannelMsg::Eof) | Some(russh::ChannelMsg::Close) | None => break,
            _ => {}
        }
    }
    let _ = sess
        .disconnect(russh::Disconnect::ByApplication, "", "en")
        .await;
    let mut text = String::from_utf8_lossy(&out).to_string();
    if truncated {
        text.push_str("\n...[输出已达上限截断]");
    }
    Ok(text)
}

fn parse_probe_full(text: &str, util_thr: f64, mem_thr: f64) -> Probe {
    let get_num = |key: &str| -> Option<i64> {
        for ln in text.lines() {
            if let Some(rest) = ln.trim().strip_prefix(&format!("{}=", key)) {
                return rest.trim().parse::<i64>().ok();
            }
        }
        None
    };
    let get_f64 = |key: &str| -> Option<f64> {
        for ln in text.lines() {
            if let Some(rest) = ln.trim().strip_prefix(&format!("{}=", key)) {
                return rest.trim().parse::<f64>().ok();
            }
        }
        None
    };
    let na = match get_num("NA") {
        Some(v) => v,
        None => {
            let raw: String = text
                .lines()
                .take(8)
                .collect::<Vec<_>>()
                .join(" | ")
                .chars()
                .take(100)
                .collect();
            return Probe::unknown(format!("解析失败 | raw={}", raw));
        }
    };
    let fd = get_num("FD").unwrap_or(0);
    let py = get_num("PY").unwrap_or(0);
    let load = get_f64("LD").unwrap_or(0.0);
    let cores = get_num("NC").unwrap_or(0);
    // CPU 满载(非 python 的编译/训练数据处理等)也算任务在跑, 不自动关机
    let load_busy = cores > 0 && load >= cores as f64;
    let mut utils: Vec<f64> = Vec::new();
    let mut mems: Vec<f64> = Vec::new();
    for ln in text.lines() {
        if ln.contains(",")
            && !ln.trim_start().starts_with("NA=")
            && !ln.trim_start().starts_with("FD=")
            && !ln.trim_start().starts_with("PY=")
            && !ln.trim_start().starts_with("LD=")
            && !ln.trim_start().starts_with("NC=")
        {
            let nums: Vec<String> = ln
                .split(|c: char| !c.is_ascii_digit())
                .filter(|s| !s.is_empty())
                .map(String::from)
                .collect();
            if nums.len() >= 2 {
                if let (Ok(u), Ok(m)) = (nums[0].parse::<f64>(), nums[1].parse::<f64>()) {
                    utils.push(u);
                    mems.push(m);
                }
            }
        }
    }
    let gpu_busy = (na > 0 && fd > 0)
        || utils.iter().any(|&u| u >= util_thr)
        || mems.iter().any(|&m| m >= mem_thr);
    let cpu_busy = py > 0 || load_busy;
    let detail = if na == 0 {
        format!("无卡模式 load={:.2}/{} task_py={}", load, cores, py)
    } else {
        let us: Vec<String> = utils.iter().map(|u| format!("{}", *u as i64)).collect();
        let ms: Vec<String> = mems.iter().map(|m| format!("{}", *m as i64)).collect();
        format!(
            "util={}% mem={}MiB gpu_fd={} task_py={} load={:.2}/{}",
            if us.is_empty() {
                "-".to_string()
            } else {
                us.join("/")
            },
            if ms.is_empty() {
                "-".to_string()
            } else {
                ms.join("/")
            },
            fd,
            py,
            load,
            cores
        )
    };
    Probe {
        ok: true,
        gpu_busy,
        cpu_busy,
        detail,
    }
}

// 供 Loops 借用检查: Value 在此模块的使用占位
pub type _Json = Value;

#[cfg(test)]
mod probe_tests {
    use super::*;

    #[test]
    fn gpu_and_cpu_busy_are_reported_separately() {
        let idle = parse_probe_full(
            "NA=1\n0 %, 10 MiB\nFD=0\n---\nPY=0\nLD=0.20\nNC=8\n",
            10.0,
            1000.0,
        );
        assert!(idle.ok && !idle.gpu_busy && !idle.cpu_busy);
        let cpu = parse_probe_full(
            "NA=1\n0 %, 10 MiB\nFD=0\n---\nPY=0\nLD=8.50\nNC=8\n",
            10.0,
            1000.0,
        );
        assert!(cpu.ok && !cpu.gpu_busy && cpu.cpu_busy);
        let py = parse_probe_full("NA=0\n---\nPY=2\nLD=0.10\nNC=8\n", 10.0, 1000.0);
        assert!(py.ok && !py.gpu_busy && py.cpu_busy);
        let nocard = parse_probe_full("NA=0\n---\nPY=0\nLD=0.05\nNC=8\n", 10.0, 1000.0);
        assert!(nocard.ok && !nocard.gpu_busy && !nocard.cpu_busy);
        let util = parse_probe_full(
            "NA=1\n95 %, 10 MiB\nFD=0\n---\nPY=0\nLD=0.10\nNC=8\n",
            10.0,
            1000.0,
        );
        assert!(util.ok && util.gpu_busy);
        let fd = parse_probe_full(
            "NA=1\n0 %, 10 MiB\nFD=3\n---\nPY=0\nLD=0.10\nNC=8\n",
            10.0,
            1000.0,
        );
        assert!(fd.ok && fd.gpu_busy);
        let mem = parse_probe_full(
            "NA=1\n0 %, 2048 MiB\nFD=0\n---\nPY=0\nLD=0.10\nNC=8\n",
            10.0,
            1000.0,
        );
        assert!(mem.ok && mem.gpu_busy);
        assert!(!parse_probe_full("garbage", 10.0, 1000.0).ok);
        assert_eq!(probe("h", 22, "p", 10.0, 1000.0).0, None);
    }
}
