//! AutoDL API 客户端 —— 与 Python server.py 的会话/重登录逻辑一致
use crate::state::{Ctx, NOTIFY_TX};
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD as B64};
use base64::Engine;
use serde_json::{json, Value};
use sha1::{Digest, Sha1};
use std::sync::Mutex;
use std::time::Duration;
use ureq::Agent;

pub const HOST: &str = "https://www.autodl.com";

#[derive(Clone, Default)]
pub struct Config {
    pub account: String,
    pub password: String,
}

fn dpapi(input: &[u8], protect: bool) -> Result<Vec<u8>, String> {
    use std::ptr::{null, null_mut};
    use winapi::um::{
        dpapi::{CryptProtectData, CryptUnprotectData, CRYPTPROTECT_UI_FORBIDDEN},
        winbase::LocalFree,
        wincrypt::DATA_BLOB,
    };
    let mut src = DATA_BLOB {
        cbData: input
            .len()
            .try_into()
            .map_err(|_| "DPAPI input too large")?,
        pbData: input.as_ptr().cast_mut(),
    };
    let mut dst = DATA_BLOB {
        cbData: 0,
        pbData: null_mut(),
    };
    // DPAPI reads src synchronously. Its output belongs to LocalAlloc, never Rust.
    unsafe {
        let ok = if protect {
            CryptProtectData(
                &mut src,
                null(),
                null_mut(),
                null_mut(),
                null_mut(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut dst,
            )
        } else {
            CryptUnprotectData(
                &mut src,
                null_mut(),
                null_mut(),
                null_mut(),
                null_mut(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut dst,
            )
        };
        if ok == 0 {
            return Err(std::io::Error::last_os_error().to_string());
        }
        if dst.pbData.is_null() {
            return Err("DPAPI returned no data".into());
        }
        let bytes = std::slice::from_raw_parts(dst.pbData, dst.cbData as usize).to_vec();
        LocalFree(dst.pbData.cast());
        Ok(bytes)
    }
}

pub fn load_config(base: &std::path::Path) -> Result<Option<Config>, String> {
    let text = match std::fs::read_to_string(base.join("config.json")) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.to_string()),
    };
    let mut v: Value = serde_json::from_str(&text).map_err(|_| "Invalid config.json")?;
    let account = v["account"].as_str().ok_or("Missing account")?.to_owned();
    let password = match v.get("password_dpapi") {
        Some(cipher) => {
            let encrypted = STANDARD
                .decode(cipher.as_str().ok_or("Invalid password_dpapi")?)
                .map_err(|_| "Invalid password_dpapi")?;
            String::from_utf8(dpapi(&encrypted, false)?).map_err(|_| "Invalid password encoding")?
        }
        None => v["password"].as_str().ok_or("Missing password")?.to_owned(),
    };
    if v.get("password").is_some() {
        v.as_object_mut().unwrap().remove("password");
        write_config(base, v, &password)?;
    }
    Ok(Some(Config { account, password }))
}

pub fn save_config(base: &std::path::Path, account: &str, password: &str) -> Result<(), String> {
    write_config(base, json!({"account": account}), password)
}

fn write_config(base: &std::path::Path, mut v: Value, password: &str) -> Result<(), String> {
    use std::io::Write;
    v["password_dpapi"] = json!(STANDARD.encode(dpapi(password.as_bytes(), true)?));
    let bytes = serde_json::to_vec_pretty(&v).map_err(|e| e.to_string())?;
    let mut nonce = [0; 12];
    getrandom::getrandom(&mut nonce).map_err(|e| e.to_string())?;
    let tmp = base.join(format!("config.{}.json", B64.encode(nonce)));
    let mut file = std::fs::File::create_new(&tmp).map_err(|e| e.to_string())?;
    let written = file.write_all(&bytes).and_then(|_| file.sync_all());
    drop(file);
    written
        .and_then(|_| std::fs::rename(&tmp, base.join("config.json")))
        .map_err(|e| {
            let _ = std::fs::remove_file(tmp);
            e.to_string()
        })
}

pub fn sha1_hex(s: &str) -> String {
    let d = Sha1::digest(s.as_bytes());
    d.iter().map(|b| format!("{:02x}", b)).collect()
}

fn new_agent() -> Agent {
    ureq::AgentBuilder::new()
        .redirects(0)
        .timeout_connect(Duration::from_secs(25))
        .timeout(Duration::from_secs(30))
        .build()
}

/// 已登录会话: agent + token(可能为 None 表示尚未登录)
pub struct Sess {
    pub agent: Agent,
    pub token: String,
}

pub struct Sessions {
    pub sub: Mutex<Option<Sess>>, // 子账号 token(sub_name claim)
    cred_override: Mutex<Option<Config>>,
    generation: AtomicU64,
}

// ureq 的 Request 不能脱离 URL 复用 headers, 直接写两个小助手:
pub fn req_get(
    agent: &Agent,
    token: Option<&str>,
    url: &str,
    timeout: Duration,
) -> Result<serde_json::Value, String> {
    let mut r = agent
        .get(url)
        .timeout(timeout)
        .set("User-Agent", "Mozilla/5.0")
        .set("Referer", &format!("{}/", HOST))
        .set("AppVersion", "v6.59.2");
    if let Some(t) = token {
        r = r.set("Authorization", t);
    }
    send_parse(r.call())
}

pub fn req_post_json(
    agent: &Agent,
    token: Option<&str>,
    url: &str,
    body: &Value,
    timeout: Duration,
) -> Result<serde_json::Value, String> {
    let mut r = agent
        .post(url)
        .timeout(timeout)
        .set("User-Agent", "Mozilla/5.0")
        .set("Content-Type", "application/json")
        .set("Referer", &format!("{}/", HOST))
        .set("AppVersion", "v6.59.2");
    if let Some(t) = token {
        r = r.set("Authorization", t);
    }
    send_parse(send_body(r, body))
}

use std::sync::atomic::{AtomicU64, Ordering};
static TX: AtomicU64 = AtomicU64::new(0);
static RX: AtomicU64 = AtomicU64::new(0);

fn send_body(r: ureq::Request, body: &Value) -> Result<ureq::Response, ureq::Error> {
    let bytes = body.to_string();
    TX.fetch_add(bytes.len() as u64, Ordering::Relaxed);
    r.send_bytes(bytes.as_bytes())
}

fn parse_response(resp: ureq::Response) -> Result<Value, String> {
    use std::io::Read;
    let mut buf = Vec::new();
    let res = resp
        .into_reader()
        .take(16 * 1024 * 1024 + 1)
        .read_to_end(&mut buf);
    RX.fetch_add(buf.len() as u64, Ordering::Relaxed);
    res.map_err(|e| e.to_string())?;
    if buf.len() > 16 * 1024 * 1024 {
        return Err("API 响应过大".into());
    }
    serde_json::from_slice(&buf).map_err(|e| e.to_string())
}

pub fn metrics() -> Value {
    use winapi::um::{
        processthreadsapi::GetCurrentProcess,
        psapi::{GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS},
    };
    let working_set = unsafe {
        let mut m: PROCESS_MEMORY_COUNTERS = std::mem::zeroed();
        m.cb = std::mem::size_of_val(&m) as u32;
        let size = m.cb;
        (GetProcessMemoryInfo(GetCurrentProcess(), &mut m, size) != 0).then_some(m.WorkingSetSize)
    };
    json!({"pid":std::process::id(), "api_request_body_bytes":TX.load(Ordering::Relaxed),
           "api_response_body_bytes":RX.load(Ordering::Relaxed), "working_set_bytes":working_set})
}

fn send_parse(res: Result<ureq::Response, ureq::Error>) -> Result<Value, String> {
    match res {
        Ok(resp) | Err(ureq::Error::Status(_, resp)) => parse_response(resp),
        Err(e) => Err(e.to_string()),
    }
}

impl Sessions {
    pub fn new() -> Sessions {
        Sessions {
            sub: Mutex::new(None),
            cred_override: Mutex::new(None),
            generation: AtomicU64::new(0),
        }
    }

    pub fn reset(&self) {
        *self.sub.lock().unwrap() = None;
    }

    pub fn generation(&self) -> u64 {
        self.generation.load(Ordering::Acquire)
    }

    pub fn set_credentials(&self, ctx: &Ctx, account: &str, password: &str) {
        let mut sub = self.sub.lock().unwrap();
        let mut st = ctx.state.lock().unwrap();
        *sub = None;
        *self.cred_override.lock().unwrap() = Some(Config {
            account: account.to_string(),
            password: password.to_string(),
        });
        crate::loops::pw_cred().lock().unwrap().clear();
        crate::ssh::clear_all_known_hosts();
        st["account"] = json!(account);
        st["instances"] = json!([]);
        st["private_images"] = json!([]);
        st["private_image_usage"] = json!({});
        st["wallet"] = json!({});
        st["sub_wallet"] = json!({});
        st["identity"] = json!({});
        st["api_msg"] = json!("");
        st["api_ok"] = json!(false);
        self.generation.fetch_add(1, Ordering::Release);
    }

    pub fn effective_cfg(&self, cfg: &Config) -> Config {
        self.cred_override
            .lock()
            .unwrap()
            .clone()
            .unwrap_or_else(|| cfg.clone())
    }

    /// 子账号登录链: sub_user/login -> sub_user/passport(带 sub_name 的子 token)
    fn build_sub(cfg: &Config) -> Result<Sess, String> {
        let agent = new_agent();
        let pw = sha1_hex(&cfg.password);
        let r = req_post_json(
            &agent,
            None,
            &format!("{}/api/v1/sub_user/login", HOST),
            &json!({"sub_name": cfg.account, "password": pw}),
            Duration::from_secs(25),
        )?;
        if r.get("code").and_then(|c| c.as_str()) != Some("Success") {
            return Err(format!(
                "login failed: {}",
                r.get("msg")
                    .map(|m| m.to_string())
                    .unwrap_or_else(|| r.to_string())
            ));
        }
        let ticket = r["data"]["ticket"]
            .as_str()
            .ok_or("login: no ticket")?
            .to_string();
        // 关键: 子账号必须走 /api/v1/sub_user/passport; 普通 passport 返回主账号 token
        let r2 = req_post_json(
            &agent,
            None,
            &format!("{}/api/v1/sub_user/passport", HOST),
            &json!({"ticket": ticket}),
            Duration::from_secs(25),
        )?;
        if r2.get("code").and_then(|c| c.as_str()) != Some("Success") {
            return Err(format!(
                "passport failed: {}",
                r2.get("msg")
                    .map(|m| m.to_string())
                    .unwrap_or_else(|| r2.to_string())
            ));
        }
        let token = r2["data"]["token"]
            .as_str()
            .ok_or("passport: no token")?
            .to_string();
        Ok(Sess { agent, token })
    }

    fn get_sub(&self, cfg: &Config) -> Result<Sess, String> {
        let mut g = self.sub.lock().unwrap();
        let eff = self.effective_cfg(cfg);
        if eff.account.trim().is_empty() || eff.password.is_empty() {
            return Err("尚未登录 AutoDL 子账号，请点击右上角登录".into());
        }
        if g.is_none() {
            *g = Some(Self::build_sub(&eff)?);
        }
        Ok(Sess {
            agent: g.as_ref().unwrap().agent.clone(),
            token: g.as_ref().unwrap().token.clone(),
        })
    }

    fn auth_failed(d: &Value, status: u16) -> bool {
        if status == 401 || status == 403 {
            return true;
        }
        let code = d.get("code").and_then(|c| c.as_str()).unwrap_or("");
        if matches!(
            code,
            "Unauthorized" | "TokenInvalid" | "TokenExpired" | "AuthorizeFailed"
        ) {
            return true;
        }
        d.get("msg")
            .and_then(|m| m.as_str())
            .map(|m| m.contains("登录超时"))
            .unwrap_or(false)
    }

    /// 子账号路径 API: 自动加 /api/v1/sub_user 前缀; 失败自动重登录重试一次
    pub fn sub_api(&self, cfg: &Config, path: &str, body: Option<&Value>) -> Result<Value, String> {
        let method = if body.is_some() { "POST" } else { "GET" };
        self.sub_api_method(cfg, method, path, body)
    }

    /// 支持 GET / POST / PUT / DELETE 的子账号路径 API (自动附加 /api/v1/sub_user 前缀与 401 重登重试)
    pub fn sub_api_method(
        &self,
        cfg: &Config,
        method: &str,
        path: &str,
        body: Option<&Value>,
    ) -> Result<Value, String> {
        let p = Self::normalize_sub_path(path);
        let (d, status) = self.sub_call_method(cfg, method, &p, body)?;
        if Sessions::auth_failed(&d, status) {
            *self.sub.lock().unwrap() = None;
            let (d, status) = self.sub_call_method(cfg, method, &p, body)?;
            if Sessions::auth_failed(&d, status) {
                *self.sub.lock().unwrap() = None;
            }
            return Ok(d);
        }
        Ok(d)
    }

    pub fn normalize_sub_path(path: &str) -> String {
        let clean = if path.starts_with('/') {
            path.to_string()
        } else {
            format!("/{}", path)
        };
        if clean.starts_with("/api/v1/sub_user") {
            clean
        } else if clean.starts_with("/api/v1") {
            clean.replacen("/api/v1", "/api/v1/sub_user", 1)
        } else {
            format!("/api/v1/sub_user{}", clean)
        }
    }

    fn sub_call(
        &self,
        cfg: &Config,
        p: &str,
        body: Option<&Value>,
    ) -> Result<(Value, u16), String> {
        let method = if body.is_some() { "POST" } else { "GET" };
        self.sub_call_method(cfg, method, p, body)
    }

    pub fn sub_call_method(
        &self,
        cfg: &Config,
        method: &str,
        p: &str,
        body: Option<&Value>,
    ) -> Result<(Value, u16), String> {
        let s = self.get_sub(cfg)?;
        let url = format!("{}{}", HOST, p);
        let m = method.trim().to_ascii_uppercase();
        let req = s
            .agent
            .request(&m, &url)
            .set("User-Agent", "Mozilla/5.0")
            .set("Referer", &format!("{}/", HOST))
            .set("AppVersion", "v6.59.2")
            .set("Authorization", &s.token)
            .timeout(Duration::from_secs(30));
        let res = match body {
            None => req.call(),
            Some(b) => send_body(req.set("Content-Type", "application/json"), b),
        };
        match res {
            Ok(resp) => {
                let status = resp.status();
                let d = parse_response(resp)?;
                Ok((d, status))
            }
            Err(ureq::Error::Status(code, resp)) => {
                let d = parse_response(resp)?;
                Ok((d, code))
            }
            Err(e) => Err(e.to_string()),
        }
    }

    /// 用指定子账号+密码试登录(不改全局会话), 返回 Result<(), String>
    pub fn try_login(account: &str, password: &str) -> Result<(), String> {
        let agent = new_agent();
        let pw = sha1_hex(password);
        let r = req_post_json(
            &agent,
            None,
            &format!("{}/api/v1/sub_user/login", HOST),
            &json!({"sub_name": account, "password": pw}),
            Duration::from_secs(25),
        )?;
        if r.get("code").and_then(|c| c.as_str()) != Some("Success") {
            return Err(format!(
                "登录失败: {}",
                r.get("msg")
                    .map(|m| m.to_string())
                    .unwrap_or_else(|| r.to_string())
            ));
        }
        let ticket = r["data"]["ticket"].as_str().unwrap_or("").to_string();
        let r2 = req_post_json(
            &agent,
            None,
            &format!("{}/api/v1/sub_user/passport", HOST),
            &json!({"ticket": ticket}),
            Duration::from_secs(25),
        )?;
        if r2.get("code").and_then(|c| c.as_str()) != Some("Success") {
            return Err(format!(
                "换票失败: {}",
                r2.get("msg")
                    .map(|m| m.to_string())
                    .unwrap_or_else(|| r2.to_string())
            ));
        }
        Ok(())
    }
}

pub fn token_valid(tok: &str) -> bool {
    let parts: Vec<&str> = tok.split('.').collect();
    if parts.len() < 2 {
        return false;
    }
    let payload = match B64.decode(parts[1]) {
        Ok(p) => p,
        Err(_) => return false,
    };
    let v: Value = match serde_json::from_slice(&payload) {
        Ok(v) => v,
        Err(_) => return false,
    };
    let exp = v.get("exp").and_then(|e| e.as_i64()).unwrap_or(0);
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    exp - now > 900
}

/// 子账号实例列表(POST /api/v1/sub_user/instance)
pub fn instances(sess: &Sessions, cfg: &Config) -> Result<Vec<Value>, String> {
    let d = sess.sub_api(cfg, "/api/v1/instance", Some(&json!({"page_size": 50})))?;
    if d.get("code").and_then(|c| c.as_str()) != Some("Success") {
        return Err(format!(
            "list failed: {}",
            d.get("msg")
                .map(|m| m.to_string())
                .unwrap_or_else(|| d.to_string())
        ));
    }
    Ok(d.get("data")
        .and_then(|x| x.get("list"))
        .and_then(|l| l.as_array())
        .cloned()
        .unwrap_or_default())
}

pub const BYTES_PER_GB: i64 = 1024 * 1024 * 1024;

pub fn gb_to_bytes(gb: i64) -> i64 {
    gb.max(0).saturating_mul(BYTES_PER_GB)
}

pub fn power(sess: &Sessions, cfg: &Config, uuid: &str, on: bool) -> Result<Value, String> {
    power_mode(sess, cfg, uuid, on, None)
}

/// 开/关机: on=true 且 mode=Some("non_gpu") 时以无卡模式开机(¥0.10/时)
pub fn power_mode(
    sess: &Sessions,
    cfg: &Config,
    uuid: &str,
    on: bool,
    mode: Option<&str>,
) -> Result<Value, String> {
    let path = if on {
        "/api/v1/instance/power_on"
    } else {
        "/api/v1/instance/power_off"
    };
    let body = if on && mode == Some("non_gpu") {
        json!({"instance_uuid": uuid, "payload": "non_gpu"})
    } else {
        json!({"instance_uuid": uuid})
    };
    sess.sub_api(cfg, path, Some(&body))
}

/// 释放(销毁)实例: 数据不可恢复
pub fn release(sess: &Sessions, cfg: &Config, uuid: &str) -> Result<Value, String> {
    sess.sub_api(
        cfg,
        "/api/v1/instance/release",
        Some(&json!({"instance_uuid": uuid})),
    )
}

#[derive(Clone, Debug)]
pub struct CreateOrderReq {
    pub machine_id: String,
    pub charge_type: String, // payg | daily | weekly | monthly
    pub gpu_num: i64,
    pub duration: i64,
    pub expand_data_disk_gb: i64,
    pub instance_name: String,
    pub base_image_uuid: String,
    pub private_image_uuid: String,
    pub reproduction_uuid: String,
    pub reproduction_id: i64,
    pub cg_application_uuid: String,
    pub cg_application_info: Value,
    pub auto_pay: bool,
}

impl Default for CreateOrderReq {
    fn default() -> Self {
        Self {
            machine_id: String::new(),
            charge_type: "payg".into(),
            gpu_num: 1,
            duration: 1,
            expand_data_disk_gb: 0,
            instance_name: String::new(),
            base_image_uuid: String::new(),
            private_image_uuid: String::new(),
            reproduction_uuid: String::new(),
            reproduction_id: 0,
            cg_application_uuid: String::new(),
            cg_application_info: json!({
                "image_name": "",
                "current_version_id": 0,
                "current_version": "",
                "image_id": 0
            }),
            auto_pay: true,
        }
    }
}

impl CreateOrderReq {
    pub fn from_task_and_machine(t: &Value, machine_id: &str, gpu_num: i64) -> Self {
        let expand_gb = t["expand_data_disk_gb"].as_i64().unwrap_or(0).max(0);
        let priv_uuid = t["private_image_uuid"]
            .as_str()
            .unwrap_or("")
            .trim()
            .to_string();
        let rep_uuid = t["reproduction_uuid"]
            .as_str()
            .unwrap_or("")
            .trim()
            .to_string();
        let cg_app_uuid = t["cg_application_uuid"]
            .as_str()
            .unwrap_or("")
            .trim()
            .to_string();
        let base_uuid = if !priv_uuid.is_empty() || !rep_uuid.is_empty() || !cg_app_uuid.is_empty()
        {
            String::new()
        } else {
            t["base_image_uuid"]
                .as_str()
                .unwrap_or("")
                .trim()
                .to_string()
        };
        let cg_info = if t["cg_application_info"].is_object() {
            t["cg_application_info"].clone()
        } else {
            json!({"image_name": "", "current_version_id": 0, "current_version": "", "image_id": 0})
        };
        Self {
            machine_id: machine_id.to_string(),
            charge_type: "payg".into(),
            gpu_num: gpu_num.max(1),
            duration: 1,
            expand_data_disk_gb: expand_gb,
            instance_name: t["instance_name"].as_str().unwrap_or("").to_string(),
            base_image_uuid: base_uuid,
            private_image_uuid: priv_uuid,
            reproduction_uuid: rep_uuid,
            reproduction_id: t["reproduction_id"].as_i64().unwrap_or(0),
            cg_application_uuid: cg_app_uuid,
            cg_application_info: cg_info,
            auto_pay: true,
        }
    }

    pub fn build_payload(&self) -> Value {
        let expand_bytes = gb_to_bytes(self.expand_data_disk_gb);
        let ct = if self.charge_type.is_empty() {
            "payg"
        } else {
            self.charge_type.as_str()
        };
        let cg_info = if self.cg_application_info.is_object() {
            self.cg_application_info.clone()
        } else {
            json!({"image_name": "", "current_version_id": 0, "current_version": "", "image_id": 0})
        };
        json!({
            "instance_info": {
                "machine_id": self.machine_id,
                "charge_type": ct,
                "req_gpu_amount": self.gpu_num.max(1),
                "base_image_uuid": self.base_image_uuid,
                "private_image_uuid": self.private_image_uuid,
                "reproduction_uuid": self.reproduction_uuid,
                "cg_application_uuid": self.cg_application_uuid,
                "cg_application_info": cg_info,
                "instance_name": self.instance_name,
                "expand_data_disk": expand_bytes,
                "reproduction_id": self.reproduction_id,
            },
            "price_info": {
                "coupon_id_list": [],
                "machine_id": self.machine_id,
                "charge_type": ct,
                "duration": self.duration.max(1),
                "num": self.gpu_num.max(1),
                "expand_data_disk": expand_bytes,
            },
        })
    }
}

/// 创建实例订单(单次非幂等请求, 超时/5xx 绝不自动重放):
/// - payg -> /api/v1/sub_user/order/instance/create/payg
/// - daily/weekly/monthly -> /api/v1/sub_user/order/instance/create/prepay (+ 可选 PUT /order/pay)
pub fn create_order_once(
    ctx: &Ctx,
    sess: &Sessions,
    cfg: &Config,
    req: &CreateOrderReq,
) -> Result<Value, String> {
    let payload = req.build_payload();
    let is_payg = req.charge_type.is_empty() || req.charge_type == "payg";
    let path = if is_payg {
        "/api/v1/sub_user/order/instance/create/payg"
    } else {
        "/api/v1/sub_user/order/instance/create/prepay"
    };
    let (mut d, status) = sess.sub_call_method(cfg, "POST", path, Some(&payload))?;
    if status >= 500 || status == 408 {
        return Err(format!("HTTP {}，需核账", status));
    }
    let code = d
        .get("code")
        .and_then(|c| c.as_str())
        .unwrap_or("")
        .to_string();
    let msg = d
        .get("msg")
        .and_then(|m| m.as_str())
        .unwrap_or("")
        .to_string();
    ctx.event(
        "rent",
        &format!(
            "租用 {}({}) x{} (扩容盘{}GB) -> {} {}",
            req.machine_id, req.charge_type, req.gpu_num, req.expand_data_disk_gb, code, msg
        ),
    );
    if !is_payg && code == "Success" && req.auto_pay {
        let order_uuid = d["data"]["uuid"]
            .as_str()
            .or_else(|| d["data"].as_str())
            .unwrap_or("")
            .to_string();
        if !order_uuid.is_empty() {
            let pay_res = sess.sub_api_method(
                cfg,
                "PUT",
                "/api/v1/order/pay",
                Some(&json!({"order_uuid": order_uuid})),
            )?;
            d["pay_result"] = pay_res;
        }
    }
    Ok(d)
}

/// 按量计费下单(子账号路径, 保持旧签名兼容)
pub fn create_payg(
    ctx: &Ctx,
    sess: &Sessions,
    cfg: &Config,
    machine_id: &str,
    gpu_num: i64,
    base_image_uuid: &str,
    instance_name: &str,
) -> Result<Value, String> {
    let req = CreateOrderReq {
        machine_id: machine_id.to_string(),
        charge_type: "payg".into(),
        gpu_num,
        base_image_uuid: base_image_uuid.to_string(),
        instance_name: instance_name.to_string(),
        ..Default::default()
    };
    create_order_once(ctx, sess, cfg, &req)
}

#[cfg(test)]
mod config_tests {
    use super::*;

    #[test]
    fn dpapi_roundtrip_and_migration() {
        let dir = std::env::temp_dir().join(format!("guard-config-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join("config.json");
        let password = "synthetic-密码-🌍";
        std::fs::write(
            &path,
            json!({"account":"demo","password":password,"extra":42}).to_string(),
        )
        .unwrap();
        let migrated = load_config(&dir).unwrap().unwrap();
        assert_eq!(migrated.password, password);
        let raw = std::fs::read_to_string(&path).unwrap();
        let config: Value = serde_json::from_str(&raw).unwrap();
        assert!(!raw.contains(password));
        assert!(config.get("password").is_none());
        assert!(config["password_dpapi"].is_string());
        assert_eq!(config["extra"], 42);
        assert_eq!(load_config(&dir).unwrap().unwrap().password, password);
        save_config(&dir, "second", "next").unwrap();
        let saved = load_config(&dir).unwrap().unwrap();
        assert_eq!(saved.account, "second");
        assert_eq!(saved.password, "next");
        std::fs::write(
            &path,
            r#"{"account":"demo","password_dpapi":"AAAA","password":"fallback"}"#,
        )
        .unwrap();
        assert!(load_config(&dir).is_err());
        std::fs::remove_file(path).unwrap();
        std::fs::remove_dir(dir).unwrap();
    }
}

#[cfg(test)]
mod metric_tests {
    use super::*;
    #[test]
    fn body_counters_and_process_working_set() {
        let agent = ureq::agent();
        let body = json!({"text":"测试"});
        let before = metrics();
        // 无效协议不会建立网络连接；统计的是交给客户端的请求体。
        assert!(send_body(agent.post("invalid://offline"), &body).is_err());
        let resp = ureq::Response::new(400, "Bad Request", "invalid").unwrap();
        assert!(parse_response(resp).is_err());
        let after = metrics();
        assert_eq!(
            after["api_request_body_bytes"].as_u64().unwrap()
                - before["api_request_body_bytes"].as_u64().unwrap(),
            body.to_string().len() as u64
        );
        assert_eq!(
            after["api_response_body_bytes"].as_u64().unwrap()
                - before["api_response_body_bytes"].as_u64().unwrap(),
            7
        );
        assert!(after["working_set_bytes"].as_u64().unwrap() > 0);
    }

    #[test]
    fn sub_path_normalization_and_order_payload_disk_and_image_fields() {
        assert_eq!(
            Sessions::normalize_sub_path("/api/v1/instance/restart"),
            "/api/v1/sub_user/instance/restart"
        );
        assert_eq!(
            Sessions::normalize_sub_path("/api/v1/sub_user/order/pay"),
            "/api/v1/sub_user/order/pay"
        );
        assert_eq!(
            Sessions::normalize_sub_path("instance/name"),
            "/api/v1/sub_user/instance/name"
        );

        assert_eq!(gb_to_bytes(0), 0);
        assert_eq!(gb_to_bytes(-10), 0);
        assert_eq!(gb_to_bytes(50), 50 * 1024 * 1024 * 1024);

        let task = json!({
            "expand_data_disk_gb": 100,
            "base_image_uuid": "base-should-be-cleared",
            "private_image_uuid": "image-priv-123",
            "instance_name": "train-exp",
        });
        let req = CreateOrderReq::from_task_and_machine(&task, "m-001", 2);
        let p = req.build_payload();
        assert_eq!(p["instance_info"]["machine_id"], "m-001");
        assert_eq!(p["instance_info"]["req_gpu_amount"], 2);
        assert_eq!(p["instance_info"]["base_image_uuid"], "");
        assert_eq!(p["instance_info"]["private_image_uuid"], "image-priv-123");
        assert_eq!(
            p["instance_info"]["expand_data_disk"],
            100 * 1024 * 1024 * 1024_i64
        );
        assert_eq!(
            p["price_info"]["expand_data_disk"],
            100 * 1024 * 1024 * 1024_i64
        );
        assert_eq!(p["price_info"]["num"], 2);
    }
}

pub fn notify(ctx: &Ctx, title: &str, text: &str) {
    let n = json!({"title": title, "text": text});
    if let Ok(tx) = NOTIFY_TX.lock() {
        if let Some(tx) = tx.as_ref() {
            let _ = tx.send(n);
            return;
        }
    }
    let _ = ctx; // 无 GUI watcher(CLI 模式)时仅事件日志
}
