//! AutoDL 守护台 Rust 版 —— 状态与持久化
//! 与 Python 版 guard_state.json / /api/state 完全兼容。
use chrono::Local;
use serde_json::{json, Value};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicI64;
use std::sync::Mutex;

pub struct Ctx {
    pub state: Mutex<Value>,
    pub base: PathBuf,
    pub logfile: PathBuf,
    pub last_scan_ts: AtomicI64, // 最近一次卡市扫描完成时间(秒)
}

pub static NOTIFY_TX: Mutex<Option<std::sync::mpsc::Sender<Value>>> = Mutex::new(None);

pub fn now_hms() -> String {
    Local::now().format("%H:%M:%S").to_string()
}

pub fn now_md_hms() -> String {
    Local::now().format("%m-%d %H:%M:%S").to_string()
}

pub fn default_gpu_catalog() -> Value {
    json!([
        // 旗舰 50 / 40 系
        {"name": "RTX 5090",         "group": "flagship",   "vram_gb": 32, "ref_price": 3.14},
        {"name": "RTX 5090 D",       "group": "flagship",   "vram_gb": 32, "ref_price": 3.14},
        {"name": "RTX 4090",         "group": "flagship",   "vram_gb": 24, "ref_price": 1.98},
        {"name": "RTX 4090D",        "group": "flagship",   "vram_gb": 24, "ref_price": 1.98},
        // 高性价比 30 / 20 系
        {"name": "RTX 3090",         "group": "consumer",   "vram_gb": 24, "ref_price": 1.39},
        {"name": "RTX 3080 Ti",      "group": "consumer",   "vram_gb": 12, "ref_price": 1.03},
        {"name": "RTX 3080x2",       "group": "consumer",   "vram_gb": 20, "ref_price": 1.35},
        {"name": "RTX 3080",         "group": "consumer",   "vram_gb": 10, "ref_price": 0.93},
        {"name": "RTX 3060",         "group": "consumer",   "vram_gb": 12, "ref_price": 0.63},
        {"name": "RTX 2080 Ti x2",   "group": "consumer",   "vram_gb": 22, "ref_price": 1.14},
        {"name": "RTX 2080 Ti",      "group": "consumer",   "vram_gb": 11, "ref_price": 0.93},
        {"name": "GTX 1080 Ti",      "group": "consumer",   "vram_gb": 11, "ref_price": 0.63},
        {"name": "TITAN Xp",         "group": "consumer",   "vram_gb": 12, "ref_price": 0.52},
        // 数据中心 / 专业大显存系
        {"name": "H20-NVLink",       "group": "datacenter", "vram_gb": 96, "ref_price": 10.50},
        {"name": "H800",             "group": "datacenter", "vram_gb": 80, "ref_price": 10.50},
        {"name": "A800-80GB-NVLink", "group": "datacenter", "vram_gb": 80, "ref_price": 8.40},
        {"name": "A800-80GB",        "group": "datacenter", "vram_gb": 80, "ref_price": 5.88},
        {"name": "A100-PCIE-40GB",   "group": "datacenter", "vram_gb": 40, "ref_price": 3.45},
        {"name": "RTX PRO 6000",     "group": "datacenter", "vram_gb": 96, "ref_price": 8.80},
        {"name": "PRO 6000 Max-Q",   "group": "datacenter", "vram_gb": 96, "ref_price": 7.15},
        {"name": "RTX 6000D",        "group": "datacenter", "vram_gb": 48, "ref_price": 6.80},
        {"name": "V100-SXM2-32GB",   "group": "datacenter", "vram_gb": 32, "ref_price": 2.40},
        {"name": "V100-32GB",        "group": "datacenter", "vram_gb": 32, "ref_price": 1.98},
        {"name": "RTX A4000",        "group": "datacenter", "vram_gb": 16, "ref_price": 0.97},
        {"name": "Tesla T4",         "group": "datacenter", "vram_gb": 16, "ref_price": 0.82},
        // vGPU 大显存系
        {"name": "vGPU-48GB-425W",   "group": "vgpu",       "vram_gb": 48, "ref_price": 2.93},
        {"name": "vGPU-48GB-350W",   "group": "vgpu",       "vram_gb": 48, "ref_price": 1.87},
        {"name": "vGPU-48GB",        "group": "vgpu",       "vram_gb": 48, "ref_price": 3.03},
        {"name": "vGPU-32GB",        "group": "vgpu",       "vram_gb": 32, "ref_price": 1.66},
    ])
}

pub fn default_regions_catalog() -> Value {
    json!([
        {"sign": "west-B",    "name": "西北B区",    "dc": "westDC3",      "visible": "all"},
        {"sign": "west-C",    "name": "西北B区",    "dc": "westDC3",      "visible": "all"},
        {"sign": "west-D",    "name": "西北B区",    "dc": "westDC3",      "visible": "all"},
        {"sign": "west-E",    "name": "西北B区",    "dc": "westDC3",      "visible": "all"},
        {"sign": "bj-B1",     "name": "北京B区",    "dc": "beijingDC2",   "visible": "all"},
        {"sign": "bj-B2",     "name": "北京B区",    "dc": "beijingDC2",   "visible": "all"},
        {"sign": "bj-B3",     "name": "北京B区",    "dc": "beijingDC2",   "visible": "all"},
        {"sign": "beijing-A", "name": "北京A区",    "dc": "beijingDC1",   "visible": "all"},
        {"sign": "beijing-B", "name": "北京A区",    "dc": "beijingDC1",   "visible": "all"},
        {"sign": "beijing-D", "name": "北京A区",    "dc": "beijingDC1",   "visible": "all"},
        {"sign": "beijing-E", "name": "北京A区",    "dc": "beijingDC1",   "visible": "all"},
        {"sign": "beijing-C", "name": "V100专区",   "dc": "beijingDC3",   "visible": "all"},
        {"sign": "nm-B1",     "name": "内蒙B区",    "dc": "neimengDC3",   "visible": "all"},
        {"sign": "nm-B2",     "name": "内蒙B区",    "dc": "neimengDC3",   "visible": "all"},
        {"sign": "nm-A1",     "name": "A800专区",   "dc": "neimengDC2",   "visible": "all"},
        {"sign": "cq-A1",     "name": "重庆A区",    "dc": "chongqingDC1", "visible": "all"},
        {"sign": "foshan-A",  "name": "佛山区",     "dc": "foshanDC1",    "visible": "all"},
        {"sign": "west-X",    "name": "西北企业区", "dc": "westDC2",      "visible": "enterprise"},
    ])
}

impl Ctx {
    pub fn new(base: PathBuf) -> Ctx {
        let _ = fs::create_dir_all(base.join("logs"));
        let logfile = base.join("logs").join("guard.log");
        let state = json!({
            "settings": {
                "guard_enabled": false,
                "specs": [],
                "specs_user_set": false,
                "custom_gpus": [],
                "manual_guards": {},
                "idle_minutes": 15,
                "watch_interval": 60,
                "busy_gpu_util": 10,
                "busy_gpu_mem": 1000,
            },
            "gpu_catalog": default_gpu_catalog(),
            "regions_catalog": default_regions_catalog(),
            "watch": {},
            "guard_last_sweep": "",
            "events": [],
            "instances": [],
            "market": {"list": [], "total_idle": 0, "total_idle_4090d": 0,
                       "total_idle_4090": 0, "idle_by_gpu": {}, "min_price_by_gpu": {},
                       "updated": "", "scanning": false, "paused": true, "error": ""},
            "images": [],
            "private_images": [],
            "private_image_usage": {},
            "cg_images": [],
            "wallet": {},
            "identity": {},
            "sub_users": [],
            "sub_wallet": {},
            "grab_tasks": [],
            "account": "",
            "api_ok": false,
            "api_msg": "",
            "updated_at": "",
        });
        Ctx {
            state: Mutex::new(state),
            base,
            logfile,
            last_scan_ts: AtomicI64::new(0),
        }
    }

    pub fn log(&self, msg: &str) {
        let line = format!("[{}] {}", Local::now().format("%Y-%m-%d %H:%M:%S"), msg);
        println!("{}", line);
        if let Ok(mut f) = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.logfile)
        {
            use std::io::Write;
            let _ = writeln!(f, "{}", line);
        }
    }

    pub fn event(&self, kind: &str, text: &str) {
        let text = {
            let mut st = self.state.lock().unwrap();
            // Upstream errors may echo the full sub-account in an event.
            let text = match st["account"].as_str().filter(|a| a.contains('@')) {
                Some(account) => text.replace(account, "sub***@***"),
                None => text.to_owned(),
            };
            let ev = json!({"t": now_hms(), "kind": kind, "text": text});
            let events = st.get_mut("events").unwrap().as_array_mut().unwrap();
            events.insert(0, ev);
            events.truncate(300);
            text
        };
        self.log(&format!("{}: {}", kind, text));
    }

    /// 载入 guard_state.json(与 Python 版兼容: settings 只取默认键, 任务保留 waiting/success/stopped)
    pub fn load_state(&self) {
        let path = self.base.join("guard_state.json");
        if let Ok(text) = fs::read_to_string(&path) {
            let saved: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
            if saved.is_object() {
                let mut st = self.state.lock().unwrap();
                if let Some(sv) = saved.get("settings").and_then(|s| s.as_object()) {
                    let def_keys = [
                        "guard_enabled",
                        "specs",
                        "specs_user_set",
                        "custom_gpus",
                        "manual_guards",
                        "idle_minutes",
                        "watch_interval",
                        "busy_gpu_util",
                        "busy_gpu_mem",
                    ];
                    let settings = st.get_mut("settings").unwrap().as_object_mut().unwrap();
                    for k in def_keys {
                        if let Some(v) = sv.get(k) {
                            settings.insert(k.to_string(), v.clone());
                        }
                    }
                }
                if saved["inventory_blocks"].is_object() {
                    st["inventory_blocks"] = saved["inventory_blocks"].clone();
                }
                if let Some(w) = saved.get("watch") {
                    st["watch"] = w.clone();
                }
                if let Some(tasks) = saved.get("grab_tasks").and_then(|t| t.as_array()) {
                    let keep: Vec<Value> = tasks
                        .iter()
                        .filter(|t| {
                            matches!(
                                t.get("status").and_then(|s| s.as_str()),
                                Some("waiting") | Some("success") | Some("stopped")
                            )
                        })
                        .cloned()
                        .collect();
                    st["grab_tasks"] = Value::Array(keep);
                }
            }
        }
        self.migrate_specs();
    }

    /// v1 specs 短名迁移: 去除旧版括注后缀(如 "RTX 4090D (24GB)" -> "RTX 4090D"), 保留任意有效卡型并合并自定义卡型到目录
    fn migrate_specs(&self) {
        {
            let mut st = self.state.lock().unwrap();
            let cur: Vec<String> = st["settings"]["specs"]
                .as_array()
                .map(|a| {
                    a.iter()
                        .filter_map(|v| v.as_str().map(String::from))
                        .collect()
                })
                .unwrap_or_default();
            let mut fixed: Vec<String> = Vec::new();
            for sp in &cur {
                let clean = sp
                    .split(" (")
                    .next()
                    .unwrap_or(sp.as_str())
                    .trim()
                    .to_string();
                if !clean.is_empty() && !fixed.contains(&clean) {
                    fixed.push(clean);
                }
            }
            let user_set = st["settings"]["specs_user_set"].as_bool().unwrap_or(false);
            let is_legacy_4090_default = !user_set
                && fixed.len() == 2
                && fixed.iter().any(|s| s == "RTX 4090D")
                && fixed.iter().any(|s| s == "RTX 4090");
            if is_legacy_4090_default {
                fixed.clear();
            }
            st["settings"]["specs"] = Value::Array(fixed.into_iter().map(Value::String).collect());

            // 将用户持久化的 custom_gpus 合并进 gpu_catalog
            let custom: Vec<String> = st["settings"]["custom_gpus"]
                .as_array()
                .map(|a| {
                    a.iter()
                        .filter_map(|v| v.as_str().map(|s| s.trim().to_string()))
                        .filter(|s| !s.is_empty())
                        .collect()
                })
                .unwrap_or_default();
            if let Some(cat) = st["gpu_catalog"].as_array_mut() {
                for g in custom {
                    if !cat.iter().any(|x| x["name"].as_str() == Some(g.as_str())) {
                        cat.push(
                            json!({"name": g, "group": "other", "vram_gb": 0, "ref_price": 0.0}),
                        );
                    }
                }
            }
        }
        self.save_state();
    }

    /// 持久化 {settings, watch, grab_tasks}
    pub fn save_state(&self) {
        if let Err(e) = self.persist_state() {
            self.log(&format!("保存状态失败: {}", e));
        }
    }

    pub fn persist_state(&self) -> std::io::Result<()> {
        static SAVE: Mutex<()> = Mutex::new(());
        let _save = SAVE.lock().unwrap();
        let snap = {
            let st = self.state.lock().unwrap();
            json!({
                "settings": st["settings"].clone(),
                "watch": st["watch"].clone(),
                "inventory_blocks": st["inventory_blocks"].clone(),
                "grab_tasks": st["grab_tasks"].clone(),
            })
        };
        let path = self.base.join("guard_state.json");
        let tmp = path.with_extension("tmp");
        let mut f = fs::File::create(&tmp)?;
        serde_json::to_writer_pretty(&mut f, &snap)?;
        f.sync_all()?;
        drop(f);
        fs::rename(tmp, path)
    }
}

pub fn base_dir() -> PathBuf {
    if let Ok(p) = std::env::current_exe() {
        if let Some(d) = p.parent() {
            return d.to_path_buf();
        }
    }
    Path::new(".").to_path_buf()
}

#[cfg(test)]
mod state_tests {
    use super::*;

    #[test]
    fn events_mask_account_in_memory_and_on_disk() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("target")
            .join(format!("event-test-{}", std::process::id()));
        let ctx = Ctx::new(dir.clone());
        ctx.state.lock().unwrap()["account"] = json!("demo@example.com");
        ctx.event("login", "Signed in as demo@example.com");
        assert_eq!(
            ctx.state.lock().unwrap()["events"][0]["text"],
            "Signed in as sub***@***"
        );
        assert!(!fs::read_to_string(&ctx.logfile)
            .unwrap()
            .contains("example.com"));
        fs::remove_file(&ctx.logfile).unwrap();
        fs::remove_dir(dir.join("logs")).unwrap();
        fs::remove_dir(dir).unwrap();
    }

    #[test]
    fn legacy_default_4090_specs_are_cleared_unless_explicitly_user_set() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("target")
            .join(format!("state-test-{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        fs::write(
            dir.join("guard_state.json"),
            serde_json::to_string(&json!({
                "settings": { "specs": ["RTX 4090D", "RTX 4090"] },
                "grab_tasks": []
            }))
            .unwrap(),
        )
        .unwrap();

        let ctx = Ctx::new(dir.clone());
        ctx.load_state();
        assert_eq!(ctx.state.lock().unwrap()["settings"]["specs"], json!([]));

        fs::write(
            dir.join("guard_state.json"),
            serde_json::to_string(&json!({
                "settings": { "specs": ["RTX 4090D", "RTX 4090"], "specs_user_set": true },
                "grab_tasks": []
            }))
            .unwrap(),
        )
        .unwrap();
        ctx.load_state();
        assert_eq!(
            ctx.state.lock().unwrap()["settings"]["specs"],
            json!(["RTX 4090D", "RTX 4090"])
        );
        let _ = fs::remove_dir_all(dir);
    }
}
