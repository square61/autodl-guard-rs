//! 后台线程: refresher / wallet / market / images / grabber / watchdog
use crate::api::{self, Config, Sessions};
use crate::ssh;
use crate::state::{now_hms, Ctx};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

fn f64_of(v: &Value, path: &[&str]) -> f64 {
    let mut cur = v;
    for k in path {
        cur = cur.get(k).unwrap_or(&Value::Null);
    }
    cur.as_f64().unwrap_or(0.0)
}

fn s_of(v: &Value, key: &str) -> Value {
    v.get(key).cloned().unwrap_or(Value::Null)
}

// ---------------------------------------------------------------- refresher
static INSTANCE_REFRESH: std::sync::OnceLock<std::thread::Thread> = std::sync::OnceLock::new();
static MARKET_THREAD: std::sync::OnceLock<std::thread::Thread> = std::sync::OnceLock::new();
static MARKET_SCAN_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
static MANUAL_SCAN_BUSY: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub fn wake_market() {
    if let Some(t) = MARKET_THREAD.get() {
        t.unpark();
    }
}

pub fn wake_refresher() {
    if let Some(t) = INSTANCE_REFRESH.get() {
        t.unpark();
    }
}

fn acceptance_step(t: &mut Value, rows: &[Value]) -> Option<String> {
    if t["acceptance_shutdown"] != true || t["status"] != "success" {
        return None;
    }
    let uuid = t["result_uuid"]
        .as_str()
        .filter(|s| !s.is_empty())?
        .to_owned();
    let mut hits = rows.iter().filter(|r| r["uuid"] == uuid.as_str());
    let row = hits.next()?;
    if hits.next().is_some() {
        return None;
    }
    match (t["acceptance_phase"].as_str(), row["status"].as_str()) {
        (Some("await_running"), Some("running")) => {
            t["running_at"] = json!(chrono::Local::now().to_rfc3339());
            t["running_gpu"] = row["snapshot_gpu_alias_name"].clone();
            t["acceptance_phase"] = json!("await_stopped");
            t["last_msg"] = json!("订单 UUID 已确认 running，立即关机，不释放");
            Some(uuid)
        }
        (Some("await_stopped"), Some("stopped")) => {
            t["stopped_at"] = json!(chrono::Local::now().to_rfc3339());
            t["acceptance_phase"] = json!("verified_stopped");
            t["last_msg"] = json!("同一订单 UUID 已确认 stopped，实例已保留");
            None
        }
        (Some("await_stopped"), Some("running"))
            if t["off_accepted"] != true
                && now_secs() - t["off_attempt_at"].as_i64().unwrap_or(0) >= 30 =>
        {
            Some(uuid)
        }
        _ => None,
    }
}

fn instance_snapshot(rows: &[Value]) -> (Vec<Value>, HashMap<String, Value>) {
    let mut credentials = HashMap::new();
    let list: Vec<Value> = rows
        .iter()
        .map(|x| {
            let jdom = x
                .get("jupyter_domain")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let jtok = x
                .get("jupyter_token")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let jport = x.get("jupyter_port").and_then(|v| v.as_i64()).unwrap_or(0);
            let phost = x.get("proxy_host").and_then(|v| v.as_str()).unwrap_or("");
            let inst_name = x.get("name").and_then(|v| v.as_str()).unwrap_or("");
            let jurl = if !jtok.is_empty() {
                if jport == 0 && !jdom.is_empty() {
                    format!("https://{}/jupyter/?token={}&title={}", jdom, jtok, inst_name)
                } else if jport > 0 && !phost.is_empty() {
                    format!("http://{}:{}/jupyter/?token={}&title={}", phost, jport, jtok, inst_name)
                } else {
                    String::new()
                }
            } else {
                String::new()
            };
            let autopanel_url = if !jtok.is_empty() {
                if jport == 0 && !jdom.is_empty() {
                    format!("https://{}/?token={}", jdom, jtok)
                } else if jport > 0 && !phost.is_empty() {
                    format!("http://{}:{}/?token={}", phost, jport, jtok)
                } else {
                    String::new()
                }
            } else {
                String::new()
            };
            let s6006_port = x.get("service_6006_port").and_then(|v| v.as_i64()).unwrap_or(0);
            let s6006_dom = x.get("service_6006_domain").and_then(|v| v.as_str()).unwrap_or("");
            let s6006_url = if s6006_port == 0 && !s6006_dom.is_empty() {
                format!("https://{}", s6006_dom)
            } else if s6006_port > 0 && !phost.is_empty() {
                format!("http://{}:{}", phost, s6006_port)
            } else {
                String::new()
            };
            let s6008_port = x.get("service_6008_port").and_then(|v| v.as_i64()).unwrap_or(0);
            let s6008_dom = x.get("service_6008_domain").and_then(|v| v.as_str()).unwrap_or("");
            let s6008_url = if s6008_port == 0 && !s6008_dom.is_empty() {
                format!("https://{}", s6008_dom)
            } else if s6008_port > 0 && !phost.is_empty() {
                format!("http://{}:{}", phost, s6008_port)
            } else {
                String::new()
            };
            let mem_b = x
                .get("mem_limit_in_byte")
                .and_then(|v| v.as_f64())
                .unwrap_or(0.0);
            let payg_p = x
                .get("payg_price")
                .and_then(|v| v.as_f64())
                .unwrap_or(0.0)
                / 1000.0;
            let img_fw = x["image_info"]["framework_name"].as_str().unwrap_or("");
            let img_ver = x["image_info"]["framework_version"].as_str().unwrap_or("");
            let img_txt = if !img_fw.is_empty() {
                format!("{} {}", img_fw, img_ver).trim().to_string()
            } else {
                x.get("image")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string()
            };
            let root_rate = x.get("root_fs_used_rate").and_then(|v| v.as_f64()).unwrap_or(0.0);
            let root_pct = ((root_rate * 100.0) * 100.0).round() / 100.0;
            let dd_used = x["usage_info"]["data_disk_used_size"].as_f64().unwrap_or(0.0);
            let dd_total = x["usage_info"]["data_disk_total_size"].as_f64().unwrap_or(0.0);
            let dd_pct = if dd_total > 0.0 {
                ((dd_used / dd_total * 100.0) * 100.0).round() / 100.0
            } else {
                0.0
            };
            let expand_bytes = x.get("expand_data_disk_size").and_then(|v| v.as_i64()).unwrap_or(0);
            let expand_gb = expand_bytes / api::BYTES_PER_GB;
            let expand_avail_gb = x
                .get("disk_expand_available")
                .and_then(|v| v.as_i64())
                .unwrap_or(0)
                / api::BYTES_PER_GB;
            let stopped_at = if x["stopped_at"]["Valid"].as_bool() == Some(true) {
                x["stopped_at"]["Time"].as_str().unwrap_or("").to_string()
            } else {
                String::new()
            };
            let expired_at = if x["expired_at"]["Valid"].as_bool() == Some(true) {
                x["expired_at"]["Time"].as_str().unwrap_or("").to_string()
            } else {
                String::new()
            };
            let timed_shutdown_at = if x["timed_shutdown_at"]["Valid"].as_bool() == Some(true) {
                x["timed_shutdown_at"]["Time"].as_str().unwrap_or("").to_string()
            } else {
                String::new()
            };
            let has_pwd = !x.get("root_password").and_then(|v| v.as_str()).unwrap_or("").is_empty();
            if let Some(uuid) = x["uuid"].as_str().filter(|u| !u.is_empty()) {
                credentials.insert(uuid.to_owned(), json!({
                    "proxy_host": phost, "ssh_port": s_of(x, "ssh_port"),
                    "root_password": x["root_password"].as_str().unwrap_or(""),
                    "jupyter_url": jurl, "autopanel_url": autopanel_url,
                }));
            }
            json!({
                "uuid": s_of(x, "uuid"), "alias": s_of(x, "machine_alias"),
                "machine_id": s_of(x, "machine_id"),
                "name": s_of(x, "name"), "status": s_of(x, "status"),
                "sub_status": s_of(x, "sub_status"),
                "pull_image_progress": x.get("pull_image_progress").and_then(|v| v.as_f64()).unwrap_or(0.0),
                "gpu": s_of(x, "snapshot_gpu_alias_name"),
                "req_gpu": s_of(x, "req_gpu_amount"),
                "idle": s_of(x, "gpu_idle_num"), "all": s_of(x, "gpu_all_num"),
                "region": s_of(x, "region_name"), "region_sign": s_of(x, "region_sign"),
                "charge": s_of(x, "charge_type"),
                "payg_price": payg_p,
                "cpu_limit": s_of(x, "cpu_limit"),
                "mem_gb": ((mem_b / 1073741824.0) * 10.0).round() / 10.0,
                "cuda": s_of(x, "highest_cuda_version"),
                "driver": s_of(x, "driver_version"),
                "ssh_command": s_of(x, "ssh_command"),
                "ssh_host": phost,
                "ssh_port": s_of(x, "ssh_port"),
                "has_ssh_pwd": has_pwd,
                "has_jupyter": !jurl.is_empty(),
                "has_autopanel": !autopanel_url.is_empty(),
                "service_6006_url": s6006_url,
                "service_6008_url": s6008_url,
                "region_customer_port_visible": s_of(x, "region_customer_port_visible"),
                "start_mode": s_of(x, "start_mode"),
                "created_at": s_of(x, "created_at"),
                "rent_deadline": s_of(x, "rent_deadline"),
                "stopped_at": stopped_at,
                "expired_at": expired_at,
                "timed_shutdown_at": timed_shutdown_at,
                "image_name": img_txt,
                "private_image_uuid": s_of(x, "private_image_uuid"),
                "reproduction_uuid": s_of(x, "reproduction_uuid"),
                "reproduction_id": s_of(x, "reproduction_id"),
                "root_fs_used_pct": root_pct,
                "data_disk_used_gb": ((dd_used / 1073741824.0) * 100.0).round() / 100.0,
                "data_disk_total_gb": ((dd_total / 1073741824.0) * 10.0).round() / 10.0,
                "data_disk_used_pct": dd_pct,
                "expand_data_disk_gb": expand_gb,
                "disk_expand_available_gb": expand_avail_gb,
                "disk_health_status": s_of(x, "disk_health_status"),
            })
        })
        .collect();
    (list, credentials)
}

pub fn refresher(ctx: Arc<Ctx>, sess: Arc<Sessions>, cfg: Arc<Config>, test_mode: bool) {
    let _ = INSTANCE_REFRESH.set(std::thread::current());
    loop {
        let generation = sess.generation();
        match api::instances(&sess, &cfg) {
            Ok(rows) => {
                let (list, credentials) = instance_snapshot(&rows);
                let mut st = ctx.state.lock().unwrap();
                if sess.generation() != generation {
                    continue;
                }
                // Replacing the vault also prunes every UUID missing from this refresh.
                *pw_cred().lock().unwrap() = credentials;
                // 超时后只复用只读实例刷新；同名同机也只是线索，不能据此确认扣费或重发。
                for task in st["grab_tasks"]
                    .as_array_mut()
                    .unwrap()
                    .iter_mut()
                    .filter(|t| t["needs_review"] == true)
                {
                    let candidates: Vec<_> = list
                        .iter()
                        .filter(|x| {
                            x["alias"]
                                .as_str()
                                .is_some_and(|a| !a.is_empty() && task["attempt_alias"] == a)
                                && (task["instance_name"].as_str().unwrap_or("").is_empty()
                                    || x["name"] == task["instance_name"])
                        })
                        .map(|x| x["uuid"].clone())
                        .collect();
                    task["review"] = json!({"checked_at":now_hms(), "possible_instance_uuids":candidates, "manual_confirmation_required":true});
                }
                st["instances"] = Value::Array(list);
                for x in &rows {
                    let ph = x.get("proxy_host").and_then(|v| v.as_str()).unwrap_or("");
                    let rp = x
                        .get("root_password")
                        .and_then(|v| v.as_str())
                        .unwrap_or("");
                    if !ph.is_empty() && !rp.is_empty() {
                        st["watch"]
                            .as_object_mut()
                            .unwrap()
                            .entry(
                                x.get("uuid")
                                    .and_then(|u| u.as_str())
                                    .unwrap_or("")
                                    .to_string(),
                            )
                            .or_insert_with(|| json!({}));
                    }
                }
                st["api_ok"] = json!(true);
                st["api_msg"] = json!("");
                st["updated_at"] = json!(now_hms());
                let mut off = Vec::new();
                let mut changed = false;
                let mut start_events: Vec<(i64, String, bool)> = Vec::new();
                {
                    // 启动确认: 抢到只代表订单创建成功, 实例真正 running 才开始计费
                    let pending: Vec<(i64, String, i64)> = st["grab_tasks"]
                        .as_array()
                        .map(|a| {
                            a.iter()
                                .filter_map(|t| {
                                    let id = t["id"].as_i64()?;
                                    let uuid = t["result_uuid"]
                                        .as_str()
                                        .filter(|u| !u.is_empty())?
                                        .to_string();
                                    Some((id, uuid, t["rent_at"].as_i64().unwrap_or(0)))
                                })
                                .collect()
                        })
                        .unwrap_or_default();
                    for (id, uuid, rent_at) in pending {
                        let row_status = st["instances"]
                            .as_array()
                            .and_then(|a| {
                                a.iter()
                                    .find(|x| x["uuid"].as_str() == Some(uuid.as_str()))
                                    .and_then(|x| x["status"].as_str().map(String::from))
                            })
                            .unwrap_or_default();
                        let Some(task) = st["grab_tasks"]
                            .as_array_mut()
                            .unwrap()
                            .iter_mut()
                            .find(|t| t["id"].as_i64() == Some(id))
                        else {
                            continue;
                        };
                        if task["status"].as_str() != Some("success") {
                            continue;
                        }
                        if row_status == "running" && task["started_ok"] != true {
                            task["started_ok"] = json!(true);
                            task["last_msg"] = json!("实例已启动运行，开始计费");
                            start_events.push((id, uuid, true));
                        } else if row_status == "shutdown"
                            && task["started_ok"] != true
                            && task["start_failed"] != true
                            && rent_at > 0
                            && now_secs() - rent_at >= 120
                        {
                            task["start_failed"] = json!(true);
                            task["last_msg"] = json!(
                                "实例创建后未能启动，平台已关机（未计费）；请检查镜像或换机器重试"
                            );
                            start_events.push((id, uuid, false));
                        }
                    }
                }
                if !test_mode {
                    for t in st["grab_tasks"].as_array_mut().unwrap() {
                        let phase = t["acceptance_phase"].clone();
                        if let Some(uuid) = acceptance_step(t, &rows) {
                            t["off_attempt_at"] = json!(now_secs());
                            off.push((t["id"].clone(), uuid));
                        }
                        changed |= phase != t["acceptance_phase"];
                    }
                }
                drop(st);
                for (id, uuid, ok) in &start_events {
                    if *ok {
                        ctx.event(
                            "grab",
                            &format!(
                                "任务#{} 实例 {} 已启动运行，开始计费",
                                id,
                                uuid.chars().take(14).collect::<String>()
                            ),
                        );
                    } else {
                        ctx.event(
                            "error",
                            &format!(
                                "任务#{} 实例 {} 创建后未能启动，平台已关机（未计费）",
                                id,
                                uuid.chars().take(14).collect::<String>()
                            ),
                        );
                    }
                }
                if changed || !off.is_empty() || !start_events.is_empty() {
                    ctx.save_state();
                }
                for (id, uuid) in off {
                    let accepted =
                        api::power(&sess, &cfg, &uuid, false).is_ok_and(|d| d["code"] == "Success");
                    if let Some(t) = ctx.state.lock().unwrap()["grab_tasks"]
                        .as_array_mut()
                        .unwrap()
                        .iter_mut()
                        .find(|t| t["id"] == id && t["result_uuid"] == uuid.as_str())
                    {
                        t["off_accepted"] = json!(accepted);
                    }
                    ctx.event(
                        "acceptance",
                        &format!(
                            "任务 {} UUID {} running，关机受理={}，等待 stopped",
                            id, uuid, accepted
                        ),
                    );
                    ctx.save_state();
                }
            }
            Err(ex) => {
                let mut st = ctx.state.lock().unwrap();
                if sess.generation() != generation {
                    continue;
                }
                st["api_ok"] = json!(false);
                st["api_msg"] = json!(ex.chars().take(120).collect::<String>());
                drop(st);
                ctx.log(&format!("refresher error: {}", ex));
            }
        }
        let pending = ctx.state.lock().unwrap()["grab_tasks"]
            .as_array()
            .unwrap()
            .iter()
            .any(|t| {
                matches!(
                    t["acceptance_phase"].as_str(),
                    Some("await_running" | "await_stopped")
                )
            });
        std::thread::park_timeout(Duration::from_secs(if pending { 2 } else { 30 }));
    }
}

pub fn pw_cred() -> &'static std::sync::Mutex<std::collections::HashMap<String, Value>> {
    static PW_CRED: std::sync::OnceLock<
        std::sync::Mutex<std::collections::HashMap<String, Value>>,
    > = std::sync::OnceLock::new();
    PW_CRED.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
}

// ---------------------------------------------------------------- wallet
pub fn wallet_loop(ctx: Arc<Ctx>, sess: Arc<Sessions>, cfg: Arc<Config>) {
    loop {
        match wallet_once(&ctx, &sess, &cfg) {
            Ok(()) => {}
            Err(ex) => ctx.log(&format!("wallet error: {}", ex)),
        }
        std::thread::sleep(Duration::from_secs(120));
    }
}

pub fn wallet_once(ctx: &Ctx, sess: &Sessions, cfg: &Config) -> Result<(), String> {
    let generation = sess.generation();
    // 优先 /api/v1/wallet/balance: 同时返回子账号虚拟余额 assets 与主账号余额 primary_account_assets (单位: 厘)
    let w = match sess.sub_api(cfg, "/api/v1/wallet/balance", None) {
        Ok(v) if v.get("code").and_then(|c| c.as_str()) == Some("Success") => v,
        _ => sess.sub_api(cfg, "/api/v1/wallet", None)?,
    };
    if w.get("code").and_then(|c| c.as_str()) == Some("Success") {
        let wd = w.get("data").cloned().unwrap_or(json!({}));
        let assets = wd.get("assets").and_then(|v| v.as_f64()).unwrap_or(0.0);
        let consumed = wd
            .get("total_consumption")
            .and_then(|v| v.as_f64())
            .unwrap_or(0.0);
        let primary = wd
            .get("primary_account_assets")
            .and_then(|v| v.as_f64())
            .unwrap_or(0.0);
        let eff_acct = sess.effective_cfg(cfg).account;
        let mut st = ctx.state.lock().unwrap();
        if sess.generation() != generation {
            return Ok(());
        }
        let username = cfg_username(&st, &eff_acct);
        st["account"] = json!(eff_acct);
        st["identity"] = json!({"sub_name": wd.get("sub_name"), "username": username,
                                "is_main": false});
        st["sub_wallet"] = json!({"assets": assets / 1000.0, "quota": assets / 1000.0,
                                  "total_consumption": consumed / 1000.0});
        if primary > 0.0 || st["wallet"].get("assets").is_none() {
            st["wallet"] = json!({"assets": primary / 1000.0});
        }
    }
    Ok(())
}

pub fn cfg_username(st: &Value, account: &str) -> String {
    if let Some(list) = st.get("sub_users").and_then(|l| l.as_array()) {
        for x in list {
            if x.get("sub_name").and_then(|s| s.as_str()) == Some(account) {
                return x
                    .get("user_name")
                    .and_then(|u| u.as_str())
                    .unwrap_or("")
                    .to_string();
            }
        }
    }
    account.split('@').next().unwrap_or("").to_string()
}

// 卡市 index-3154864d.js 和创建页 index-e618a132.js 用排除表 3/4/5/6，未列出合法状态全集。
// 仅 2 有普通子账号正例；其他值即使页面按钮可能亮起也不放行，宁可漏选。
fn rentable_slots(
    online: &Value,
    idle: &Value,
    max: &Value,
    bound: &Value,
    need: i64,
) -> Option<i64> {
    let (max, bound) = (max.as_i64()?, bound.as_i64()?);
    if online.as_i64()? != 2 || need < 1 || idle.as_i64()? < need || bound < 0 || max <= bound {
        return None;
    }
    Some(max - bound)
}

fn slot_recheck(blocked: &mut serde_json::Map<String, Value>, mid: &str, slots: i64) -> bool {
    if blocked
        .get(mid)
        .is_some_and(|v| v.as_i64().is_none_or(|old| slots <= old))
    {
        return false;
    }
    blocked.remove(mid);
    true
}

fn finish_complete_scan(blocked: &mut serde_json::Map<String, Value>, observed: &HashSet<String>) {
    blocked.retain(|id, _| observed.contains(id));
}

// ---------------------------------------------------------------- market
const MARKET_PAGE_LIMIT: i64 = 80;
const MARKET_PAGE_SIZE: i64 = 250;

pub fn default_public_region_signs() -> Vec<String> {
    vec![
        "west-B",
        "west-C",
        "west-D",
        "west-E",
        "bj-B1",
        "bj-B2",
        "bj-B3",
        "beijing-A",
        "beijing-B",
        "beijing-D",
        "beijing-E",
        "beijing-C",
        "nm-B1",
        "nm-B2",
        "nm-A1",
        "cq-A1",
        "foshan-A",
    ]
    .into_iter()
    .map(String::from)
    .collect()
}

#[derive(Clone, Debug)]
pub struct ManualScanOpts {
    pub specs: Vec<String>,
    pub regions: Vec<String>,
    pub charge_type: String,
    pub min_idle_gpu: i64,
    pub mount_net_disk: bool,
}

impl Default for ManualScanOpts {
    fn default() -> Self {
        Self {
            specs: Vec::new(),
            regions: Vec::new(),
            charge_type: "payg".into(),
            min_idle_gpu: 1,
            mount_net_disk: false,
        }
    }
}

pub(crate) fn market_body_with_regions(
    opts: &ManualScanOpts,
    regions: &[String],
    page: i64,
    page_size: i64,
) -> Value {
    let ct = if opts.charge_type.is_empty() {
        "payg"
    } else {
        opts.charge_type.as_str()
    };
    let non_empty_regions: Vec<String> = regions
        .iter()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty() && *s != "all")
        .map(String::from)
        .collect();
    let region_list = if non_empty_regions.is_empty() {
        default_public_region_signs()
    } else {
        non_empty_regions
    };
    json!({
        "charge_type": ct,
        "region_sign": "",
        "region_sign_list": region_list,
        "cpu_arch": ["x86"],
        "chip_corp": ["nvidia"],
        "gpu_type_name": opts.specs,
        "machine_tag_name": [],
        "gpu_idle_num": opts.min_idle_gpu.max(0),
        "mount_net_disk": opts.mount_net_disk,
        "instance_disk_size_order": "",
        "date_range": "",
        "date_from": "",
        "date_to": "",
        "page_index": page,
        "page_size": page_size,
        "pay_price_order": "",
        "gpu_idle_type": "",
        "default_order": true
    })
}

/// 同步官方地区目录并按当前登录子账号探测一次企业专区(如 west-X)访问权限
pub fn sync_regions_and_permissions(ctx: &Ctx, sess: &Sessions, cfg: &Config) {
    let generation = sess.generation();
    let eff_acct = sess.effective_cfg(cfg).account;
    let need_region_sync = {
        let st = ctx.state.lock().unwrap();
        st["regions_synced_acct"].as_str() != Some(eff_acct.as_str())
    };
    if need_region_sync {
        if let Ok(rd) = sess.sub_api(cfg, "/api/v1/region/list", None) {
            if rd.get("code").and_then(|c| c.as_str()) == Some("Success") {
                if let Some(arr) = rd.get("data").and_then(|d| d.as_array()) {
                    let mut st = ctx.state.lock().unwrap();
                    if generation != sess.generation() {
                        return;
                    }
                    if let Some(rcat) = st["regions_catalog"].as_array_mut() {
                        for r in arr {
                            let sign = r["region_sign"].as_str().unwrap_or("").trim();
                            let name = r["region_name"].as_str().unwrap_or("").trim();
                            let dc = r["data_center"].as_str().unwrap_or("").trim();
                            let vis = r["visible"].as_str().unwrap_or("all").trim();
                            if sign.is_empty() || name.contains("摩尔线程") {
                                continue;
                            }
                            if let Some(ex) =
                                rcat.iter_mut().find(|x| x["sign"].as_str() == Some(sign))
                            {
                                if !name.is_empty() {
                                    ex["name"] = json!(name);
                                }
                                if !dc.is_empty() {
                                    ex["dc"] = json!(dc);
                                }
                                ex["visible"] = json!(vis);
                            } else {
                                rcat.push(json!({
                                    "sign": sign,
                                    "name": name,
                                    "dc": dc,
                                    "visible": vis,
                                }));
                            }
                        }
                    }
                    st["regions_synced_acct"] = json!(eff_acct);
                }
            }
        }
    }

    let (need_ent_probe, ent_sign) = {
        let st = ctx.state.lock().unwrap();
        let checked = st["enterprise_checked_acct"].as_str() == Some(eff_acct.as_str());
        let first_ent = st["regions_catalog"].as_array().and_then(|a| {
            a.iter()
                .find(|x| x["visible"].as_str() == Some("enterprise"))
                .and_then(|x| x["sign"].as_str().map(String::from))
        });
        (!checked, first_ent)
    };
    if need_ent_probe {
        if let Some(sign) = ent_sign {
            let probe_body = market_body_with_regions(
                &ManualScanOpts::default(),
                std::slice::from_ref(&sign),
                1,
                1,
            );
            if let Ok(r) = sess.sub_api(cfg, "/api/v1/user/machine/list", Some(&probe_body)) {
                let allowed = r.get("code").and_then(|c| c.as_str()) == Some("Success");
                let mut st = ctx.state.lock().unwrap();
                if generation != sess.generation() {
                    return;
                }
                st["enterprise_allowed"] = json!(allowed);
                st["enterprise_checked_acct"] = json!(eff_acct);
                if let Some(rcat) = st["regions_catalog"].as_array_mut() {
                    for item in rcat.iter_mut() {
                        if item["visible"].as_str() == Some("enterprise") {
                            item["forbidden"] = json!(!allowed);
                        }
                    }
                }
            }
        } else {
            let mut st = ctx.state.lock().unwrap();
            if generation != sess.generation() {
                return;
            }
            st["enterprise_allowed"] = json!(false);
            st["enterprise_checked_acct"] = json!(eff_acct);
        }
    }
}

/// 将用户请求的地区列表展开为 AutoDL 必填的非空 region_sign_list(自动排除无权限的企业区)
fn resolve_scan_regions(
    ctx: &Ctx,
    sess: &Sessions,
    cfg: &Config,
    requested: &[String],
) -> Vec<String> {
    sync_regions_and_permissions(ctx, sess, cfg);
    let explicit: Vec<String> = requested
        .iter()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty() && *s != "all")
        .map(String::from)
        .collect();
    if !explicit.is_empty() {
        return explicit;
    }
    let st = ctx.state.lock().unwrap();
    let ent_ok = st["enterprise_allowed"].as_bool().unwrap_or(false);
    let mut signs: Vec<String> = st["regions_catalog"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter(|r| {
                    let vis = r["visible"].as_str().unwrap_or("all");
                    vis == "all" || (vis == "enterprise" && ent_ok)
                })
                .filter_map(|r| r["sign"].as_str().map(String::from))
                .filter(|s| !s.is_empty())
                .collect()
        })
        .unwrap_or_default();
    if signs.is_empty() {
        signs = default_public_region_signs();
    }
    signs
}

fn public_only_regions(ctx: &Ctx, regions: &[String]) -> Vec<String> {
    let st = ctx.state.lock().unwrap();
    let ent_signs: HashSet<String> = st["regions_catalog"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter(|r| r["visible"].as_str() == Some("enterprise"))
                .filter_map(|r| r["sign"].as_str().map(String::from))
                .collect()
        })
        .unwrap_or_else(|| HashSet::from(["west-X".to_string()]));
    regions
        .iter()
        .filter(|s| !ent_signs.contains(s.as_str()))
        .cloned()
        .collect()
}

fn market_page_opts_regions(
    sess: &Sessions,
    cfg: &Config,
    opts: &ManualScanOpts,
    regions: &[String],
    page: i64,
) -> Result<Value, String> {
    let mut r = sess
        .sub_api(
            cfg,
            "/api/v1/user/machine/list",
            Some(&market_body_with_regions(
                opts,
                regions,
                page,
                MARKET_PAGE_SIZE,
            )),
        )
        .map_err(|_| "卡市连接失败".to_string())?;
    if r["code"] != "Success" {
        let code = r["code"].as_str().unwrap_or("Unknown");
        let msg = r["msg"].as_str().unwrap_or("");
        if msg.contains("无当前资源访问权限") {
            return Err(
                "PERMISSION_DENIED:当前登录子账号无企业专区访问权限（请取消勾选「西北企业区」或切换企业认证子账号）"
                    .into(),
            );
        }
        if !msg.is_empty() {
            return Err(format!("卡市接口返回: {} ({})", msg, code));
        }
        return Err(format!("卡市响应异常 ({})", code));
    }
    if !r["data"]["list"].is_array() || r["data"]["page_index"].as_i64() != Some(page) {
        return Err("卡市响应结构或页码无效".into());
    }
    Ok(r["data"].take())
}

#[derive(Default)]
struct MarketPages {
    latest: std::collections::BTreeMap<String, (i64, Value)>,
    stats: Vec<Value>,
    first: Option<u64>,
    uncertain: bool,
    complete: bool,
    rows: usize,
}
impl MarketPages {
    fn ingest(&mut self, page: i64, d: &Value) -> bool {
        let list = d["list"].as_array().unwrap();
        let before = self.latest.len();
        let mut duplicates = 0;
        for row in list {
            if let Some(id) = row["machine_id"].as_str().filter(|id| !id.is_empty()) {
                duplicates += usize::from(
                    self.latest
                        .insert(id.to_owned(), (page, row.clone()))
                        .is_some(),
                );
            } else {
                self.uncertain = true;
            }
        }
        self.rows += list.len();
        let total = d["result_total"].as_u64();
        if page == 1 {
            self.first = total;
        }
        self.uncertain |= duplicates > 0 || total.is_none() || total != self.first;
        self.stats
            .push(json!({"page":page,"len":list.len(),"total":total,"duplicates":duplicates}));
        self.complete = !self.uncertain && total == Some(self.latest.len() as u64);
        self.complete
            || total.is_some_and(|n| self.rows as u64 >= n)
            || self.latest.len() == before
            || page >= MARKET_PAGE_LIMIT
    }
}

/// 根据当前 waiting 任务聚合需要扫描的卡型列表; 空 Vec 表示全量 NVIDIA x86 卡型。
fn active_grab_specs(st: &Value) -> Vec<String> {
    let waiting: Vec<&Value> = st["grab_tasks"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter(|t| t["status"].as_str() == Some("waiting"))
                .collect()
        })
        .unwrap_or_default();
    if waiting.is_empty() {
        return st["settings"]["specs"]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|v| v.as_str().map(String::from))
                    .collect()
            })
            .unwrap_or_default();
    }
    let mut union_specs: Vec<String> = Vec::new();
    for t in waiting {
        let f = GrabFilter::from_task(t);
        if f.is_all_gpus() {
            return Vec::new(); // 任一任务选了全部卡型或指定单机 -> 全量扫描
        }
        for g in f.gpus {
            if !union_specs.contains(&g) {
                union_specs.push(g);
            }
        }
    }
    union_specs
}

/// 根据当前 waiting 任务聚合需要扫描的地区列表; 空 Vec 表示扫描当前账号可访问的全部地区。
fn active_grab_regions(st: &Value) -> Vec<String> {
    let waiting: Vec<&Value> = st["grab_tasks"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter(|t| t["status"].as_str() == Some("waiting"))
                .collect()
        })
        .unwrap_or_default();
    if waiting.is_empty() {
        return Vec::new();
    }
    let mut union_regions: Vec<String> = Vec::new();
    for t in waiting {
        if t["machine_id"]
            .as_str()
            .is_some_and(|s| !s.trim().is_empty())
        {
            return Vec::new();
        }
        let f = GrabFilter::from_task(t);
        if f.regions.is_empty() || f.regions.iter().any(|r| r == "all") {
            return Vec::new();
        }
        for r in f.regions {
            if !union_regions.contains(&r) {
                union_regions.push(r);
            }
        }
    }
    union_regions
}

pub fn market_scan(ctx: &Ctx, sess: &Sessions, cfg: &Config) -> Result<(), String> {
    let (specs, regions) = {
        let st = ctx.state.lock().unwrap();
        (active_grab_specs(&st), active_grab_regions(&st))
    };
    let opts = ManualScanOpts {
        specs,
        regions,
        ..Default::default()
    };
    market_scan_with_opts(ctx, sess, cfg, &opts, false)
}

pub fn trigger_manual_scan(
    ctx: Arc<Ctx>,
    sess: Arc<Sessions>,
    cfg: Arc<Config>,
    specs: Vec<String>,
) -> bool {
    trigger_manual_scan_opts(
        ctx,
        sess,
        cfg,
        ManualScanOpts {
            specs,
            ..Default::default()
        },
    )
}

pub fn trigger_manual_scan_opts(
    ctx: Arc<Ctx>,
    sess: Arc<Sessions>,
    cfg: Arc<Config>,
    opts: ManualScanOpts,
) -> bool {
    if MANUAL_SCAN_BUSY
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        return false;
    }
    ctx.state.lock().unwrap()["market"]["scanning"] = json!(true);
    std::thread::spawn(move || {
        struct Guard;
        impl Drop for Guard {
            fn drop(&mut self) {
                MANUAL_SCAN_BUSY.store(false, Ordering::SeqCst);
            }
        }
        let _g = Guard;
        let _lk = MARKET_SCAN_LOCK.lock().unwrap();
        ctx.state.lock().unwrap()["market"]["scanning"] = json!(true);
        if let Err(ex) = market_scan_with_opts(&ctx, &sess, &cfg, &opts, true) {
            let mut st = ctx.state.lock().unwrap();
            st["market"]["scanning"] = json!(false);
            st["market"]["error"] = json!(ex.chars().take(150).collect::<String>());
        }
    });
    true
}

pub fn market_scan_specs(
    ctx: &Ctx,
    sess: &Sessions,
    cfg: &Config,
    specs: &[String],
    is_manual: bool,
) -> Result<(), String> {
    let opts = ManualScanOpts {
        specs: specs.to_vec(),
        ..Default::default()
    };
    market_scan_with_opts(ctx, sess, cfg, &opts, is_manual)
}

pub fn market_scan_with_opts(
    ctx: &Ctx,
    sess: &Sessions,
    cfg: &Config,
    opts: &ManualScanOpts,
    is_manual: bool,
) -> Result<(), String> {
    let specs = &opts.specs;
    let mut observed = HashSet::new();
    let mut blocked = ctx.state.lock().unwrap()["inventory_blocks"]
        .as_object()
        .cloned()
        .unwrap_or_default();
    let before = blocked.clone();
    let mut rejected = 0;
    let mut out: Vec<Value> = Vec::new();
    let mut total_idle = 0i64;
    let mut idle_4090d = 0i64;
    let mut idle_4090 = 0i64;
    let mut idle_by_gpu: std::collections::BTreeMap<String, i64> =
        std::collections::BTreeMap::new();
    let mut min_price_by_gpu: std::collections::BTreeMap<String, f64> =
        std::collections::BTreeMap::new();
    let mut vram_by_gpu: std::collections::BTreeMap<String, i64> =
        std::collections::BTreeMap::new();
    let mut seen_regions: Vec<(String, String)> = Vec::new();
    let mut eff_regions = resolve_scan_regions(ctx, sess, cfg, &opts.regions);
    let mut pages = MarketPages::default();
    for page in 1..=MARKET_PAGE_LIMIT {
        match market_page_opts_regions(sess, cfg, opts, &eff_regions, page) {
            Ok(d) => {
                if pages.ingest(page, &d) {
                    break;
                }
            }
            Err(e) if page == 1 && e.starts_with("PERMISSION_DENIED:") => {
                let fallback = public_only_regions(ctx, &eff_regions);
                if !fallback.is_empty() && fallback.len() < eff_regions.len() {
                    eff_regions = fallback;
                    match market_page_opts_regions(sess, cfg, opts, &eff_regions, 1) {
                        Ok(d) => {
                            if pages.ingest(1, &d) {
                                break;
                            }
                        }
                        Err(e2) => {
                            return Err(e2.trim_start_matches("PERMISSION_DENIED:").to_string());
                        }
                    }
                } else {
                    return Err(e.trim_start_matches("PERMISSION_DENIED:").to_string());
                }
            }
            Err(_) if page > 1 => break,
            Err(e) => return Err(e.trim_start_matches("PERMISSION_DENIED:").to_string()),
        }
    }
    for (mid, (page, x)) in &pages.latest {
        let mid = mid.as_str();
        observed.insert(mid.to_owned());
        if let (Some(rs), Some(rn)) = (x["region_sign"].as_str(), x["region_name"].as_str()) {
            if !rs.is_empty() && !seen_regions.iter().any(|(s, _)| s == rs) {
                seen_regions.push((rs.to_string(), rn.to_string()));
            }
        }
        let Some(slots) = rentable_slots(
            &x["on_line"],
            &x["gpu_idle_num"],
            &x["max_instance_num"],
            &x["binding_instance_num"],
            1,
        ) else {
            rejected += 1;
            continue;
        };
        if !slot_recheck(&mut blocked, mid, slots) {
            rejected += 1;
            continue;
        }
        let idle = x["gpu_idle_num"].as_i64().unwrap();
        let max_inst = &x["max_instance_num"];
        let binding = &x["binding_instance_num"];
        let find_sku = |ty: &str| -> Option<Value> {
            x.get("machine_sku_info")
                .and_then(|s| s.as_array())
                .and_then(|arr| {
                    arr.iter()
                        .find(|k| k.get("type").and_then(|t| t.as_str()) == Some(ty))
                })
                .cloned()
        };
        let sku = find_sku("payg");
        let price = sku
            .as_ref()
            .and_then(|s| s.get("current_price"))
            .and_then(|v| v.as_f64())
            .unwrap_or_else(|| x.get("payg_price").and_then(|v| v.as_f64()).unwrap_or(0.0));
        let member_price = sku
            .as_ref()
            .and_then(|s| s.get("level_config"))
            .and_then(|lc| lc.as_array())
            .and_then(|arr| {
                arr.iter()
                    .find(|l| l.get("level_name").and_then(|n| n.as_str()) == Some("member_user"))
            })
            .and_then(|l| l.get("discounted_price"))
            .and_then(|v| v.as_f64())
            .unwrap_or(0.0)
            / 1000.0;
        let daily_price = find_sku("daily")
            .and_then(|s| s.get("current_price").and_then(|v| v.as_f64()))
            .unwrap_or(0.0)
            / 1000.0;
        let weekly_price = find_sku("weekly")
            .and_then(|s| s.get("current_price").and_then(|v| v.as_f64()))
            .unwrap_or(0.0)
            / 1000.0;
        let monthly_price = find_sku("monthly")
            .and_then(|s| s.get("current_price").and_then(|v| v.as_f64()))
            .unwrap_or(0.0)
            / 1000.0;
        let disk_daily_price_per_gb = x["data_disk_expand_price"]["daily_price"]
            .as_f64()
            .unwrap_or(0.0)
            / 1000.0;
        let rent_mode = x
            .get("rent_mode")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let mount_net_disk = x
            .get("mount_net_disk")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let pay_daily = x
            .get("pay_daily")
            .and_then(|v| v.as_bool())
            .unwrap_or(daily_price > 0.0);
        let pay_weekly = x
            .get("pay_weekly")
            .and_then(|v| v.as_bool())
            .unwrap_or(weekly_price > 0.0);
        let pay_monthly = x
            .get("pay_monthly")
            .and_then(|v| v.as_bool())
            .unwrap_or(monthly_price > 0.0);
        let gname = x
            .get("gpu_name")
            .and_then(|g| g.as_str())
            .unwrap_or("")
            .to_string();
        let mem = x.get("mem_per_gpu").and_then(|v| v.as_f64()).unwrap_or(0.0);
        let vram_gb = (x.get("gpu_memory").and_then(|v| v.as_f64()).unwrap_or(0.0) / 1073741824.0)
            .round() as i64;
        let free_disk_gb = (x
            .get("max_instance_disk_size")
            .and_then(|v| v.as_f64())
            .unwrap_or(0.0)
            / 1073741824.0)
            .round() as i64;
        let expand_disk_gb = (x
            .get("max_data_disk_expand_size")
            .and_then(|v| v.as_f64())
            .unwrap_or(0.0)
            / 1073741824.0)
            .floor() as i64;
        let deadline = x
            .get("rent_deadline")
            .and_then(|v| v.as_str())
            .map(|s| s.split('T').next().unwrap_or(s).to_string())
            .unwrap_or_default();
        let cpu_name = x["machine_base_info"]["cpu_name"]
            .as_str()
            .unwrap_or("")
            .to_string();
        let cpu_freq = x["machine_base_info"]["cpu_basic_frequency"]
            .as_str()
            .unwrap_or("")
            .to_string();
        let price_h = price / 1000.0;
        out.push(json!({
            "page": page, "machine_id": x.get("machine_id"), "alias": x.get("machine_alias"),
            "region": x.get("region_name"), "region_sign": x.get("region_sign"),
            "gpu": gname, "gpu_vram_gb": vram_gb,
            "idle": idle, "all": x.get("gpu_number"),
            "rent_mode": rent_mode,
            "mount_net_disk": mount_net_disk,
            "on_line": x["on_line"], "max_inst": max_inst, "binding": binding, "slots": slots,
            "price_hour_per_gpu": price_h,
            "member_price_hour": member_price,
            "daily_price": daily_price,
            "weekly_price": weekly_price,
            "monthly_price": monthly_price,
            "pay_daily": pay_daily,
            "pay_weekly": pay_weekly,
            "pay_monthly": pay_monthly,
            "disk_daily_price_per_gb": disk_daily_price_per_gb,
            "cuda": x.get("highest_cuda_version"),
            "driver": x.get("driver_version"),
            "cpu_per_gpu": x.get("cpu_per_gpu"),
            "cpu_name": cpu_name,
            "cpu_freq": cpu_freq,
            "mem_per_gpu_gb": ((mem / 1073741824.0) * 10.0).round() / 10.0,
            "disk_type": x.get("disk_type"),
            "free_disk_gb": free_disk_gb,
            "expand_disk_gb": expand_disk_gb,
            "rent_deadline": deadline,
        }));
        total_idle += idle;
        if gname == "RTX 4090D" {
            idle_4090d += idle;
        }
        if gname == "RTX 4090" {
            idle_4090 += idle;
        }
        if !gname.is_empty() {
            *idle_by_gpu.entry(gname.clone()).or_insert(0) += idle;
            if price_h > 0.0 {
                let mp = min_price_by_gpu.entry(gname.clone()).or_insert(price_h);
                if price_h < *mp {
                    *mp = price_h;
                }
            }
            if vram_gb > 0 {
                vram_by_gpu.entry(gname).or_insert(vram_gb);
            }
        }
    }
    out.sort_by(|a, b| {
        let ai = a["idle"].as_i64().unwrap_or(0);
        let bi = b["idle"].as_i64().unwrap_or(0);
        let ap = a["price_hour_per_gpu"].as_f64().unwrap_or(0.0);
        let bp = b["price_hour_per_gpu"].as_f64().unwrap_or(0.0);
        bi.cmp(&ai)
            .then(ap.partial_cmp(&bp).unwrap_or(std::cmp::Ordering::Equal))
    });
    ctx.last_scan_ts.store(now_secs(), Ordering::Relaxed);
    let mut st = ctx.state.lock().unwrap();
    if pages.complete
        && (!is_manual
            || (specs.is_empty()
                && opts.regions.is_empty()
                && opts.charge_type == "payg"
                && !opts.mount_net_disk))
    {
        finish_complete_scan(&mut blocked, &observed);
    }
    let changed = blocked != before;
    st["inventory_blocks"] = Value::Object(blocked);
    // 动态合并新发现的 GPU 卡型与地区到目录
    if let Some(cat) = st["gpu_catalog"].as_array_mut() {
        for (g, &mp) in &min_price_by_gpu {
            let vram = vram_by_gpu.get(g).copied().unwrap_or(0);
            if let Some(item) = cat
                .iter_mut()
                .find(|c| c["name"].as_str() == Some(g.as_str()))
            {
                if mp > 0.0 {
                    item["ref_price"] = json!(mp);
                }
                if vram > 0 {
                    item["vram_gb"] = json!(vram);
                }
            } else {
                cat.push(json!({"name": g, "group": "other", "vram_gb": vram, "ref_price": mp}));
            }
        }
    }
    if let Some(rcat) = st["regions_catalog"].as_array_mut() {
        for (rs, rn) in seen_regions {
            if !rcat.iter().any(|r| r["sign"].as_str() == Some(rs.as_str())) {
                rcat.push(json!({"sign": rs, "name": rn, "dc": ""}));
            }
        }
    }
    let has_waiting = waiting_count(&st) > 0;
    st["market"] = json!({"list": out, "complete": pages.complete, "pages": pages.stats,
                          "unique": observed.len(), "excluded": rejected, "total_idle": total_idle,
                          "total_idle_4090d": idle_4090d, "total_idle_4090": idle_4090,
                          "idle_by_gpu": idle_by_gpu, "min_price_by_gpu": min_price_by_gpu,
                          "scanned_specs": specs,
                          "charge_type": opts.charge_type,
                          "mount_net_disk": opts.mount_net_disk,
                          "updated": now_hms(), "scanning": false, "paused": !has_waiting, "error": ""});
    drop(st);
    if changed {
        ctx.persist_state()
            .map_err(|_| "复核状态保存失败，不下单")?;
    }
    Ok(())
}

pub fn market_loop(ctx: Arc<Ctx>, sess: Arc<Sessions>, cfg: Arc<Config>, test_mode: bool) {
    let _ = MARKET_THREAD.set(std::thread::current());
    loop {
        let start = std::time::Instant::now();
        if any_waiting_task(&ctx) {
            let res = {
                let _lk = MARKET_SCAN_LOCK.lock().unwrap();
                refresh_grab_market(&ctx, &sess, &cfg)
            };
            match res {
                Ok(market) if !test_mode => grab_round(&ctx, &sess, &cfg, &market),
                Ok(_) => (),
                Err(ex) => ctx.event("error", &format!("卡市扫描失败，不下单: {}", ex)),
            }
            // 有等待任务: 15 秒一轮, 扣掉本轮扫描耗时 (park_timeout 支持新任务立即唤醒)
            std::thread::park_timeout(Duration::from_secs(15).saturating_sub(start.elapsed()));
        } else {
            // 没有 waiting 任务: 不发任何卡市请求, 只在本地标记暂停, 3 秒后复查任务(或新任务立即唤醒)
            pause_market(&ctx);
            std::thread::park_timeout(Duration::from_secs(3));
        }
    }
}

fn waiting_count(st: &Value) -> usize {
    st["grab_tasks"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter(|t| t["status"].as_str() == Some("waiting"))
                .count()
        })
        .unwrap_or(0)
}

fn any_waiting_task(ctx: &Ctx) -> bool {
    waiting_count(&ctx.state.lock().unwrap()) > 0
}

fn pause_market(ctx: &Ctx) {
    if MANUAL_SCAN_BUSY.load(Ordering::SeqCst) {
        return;
    }
    let mut st = ctx.state.lock().unwrap();
    if st["market"]["paused"] == true || st["market"]["scanning"] == true {
        return;
    }
    st["market"]["paused"] = json!(true);
    st["market"]["scanning"] = json!(false);
}

pub fn images_loop(ctx: Arc<Ctx>, sess: Arc<Sessions>, cfg: Arc<Config>) {
    loop {
        images_once(&ctx, &sess, &cfg);
        std::thread::sleep(Duration::from_secs(600));
    }
}

pub fn images_once(ctx: &Ctx, sess: &Sessions, cfg: &Config) {
    // 1. 同步平台官方地区列表与当前子账号企业区访问权限
    sync_regions_and_permissions(ctx, sess, cfg);
    // 1b. 动态同步平台官方 NVIDIA x86 显卡型号目录(自动发现新上架卡型)
    if let Ok(gd) = sess.sub_api(cfg, "/api/v1/machine/gpu_type", None) {
        if gd.get("code").and_then(|c| c.as_str()) == Some("Success") {
            if let Some(arr) = gd.get("data").and_then(|d| d.as_array()) {
                let mut st = ctx.state.lock().unwrap();
                if let Some(cat) = st["gpu_catalog"].as_array_mut() {
                    for g in arr {
                        if g["chip_corp"].as_str() != Some("nvidia")
                            || g["cpu_arch"].as_str() != Some("x86")
                        {
                            continue;
                        }
                        let gname = g["gpu_name"].as_str().unwrap_or("").trim();
                        if gname.is_empty() {
                            continue;
                        }
                        let vram_gb =
                            (g["gpu_memory"].as_f64().unwrap_or(0.0) / 1073741824.0).round() as i64;
                        if let Some(ex) = cat.iter_mut().find(|c| c["name"].as_str() == Some(gname))
                        {
                            if vram_gb > 0 && ex["vram_gb"].as_i64().unwrap_or(0) == 0 {
                                ex["vram_gb"] = json!(vram_gb);
                            }
                        } else {
                            let grp = if gname.starts_with("vGPU") {
                                "vgpu"
                            } else if gname.contains("5090") || gname.contains("4090") {
                                "flagship"
                            } else if gname.starts_with("RTX 30")
                                || gname.starts_with("RTX 20")
                                || gname.starts_with("GTX")
                            {
                                "consumer"
                            } else {
                                "datacenter"
                            };
                            cat.push(json!({
                                "name": gname,
                                "group": grp,
                                "vram_gb": vram_gb,
                                "ref_price": 0.0,
                            }));
                        }
                    }
                }
            }
        }
    }
    // 2. 基础镜像(严格保留 NVIDIA x86)
    match sess.sub_api(cfg, "/api/v1/image/get", Some(&json!({}))) {
        Ok(d) => {
            if d.get("code").and_then(|c| c.as_str()) == Some("Success") {
                let imgs: Vec<Value> = d
                    .get("data")
                    .and_then(|x| x.as_array())
                    .cloned()
                    .unwrap_or_default()
                    .iter()
                    .filter(|x| x.get("is_off").and_then(|v| v.as_bool()) != Some(true))
                    .filter(|x| {
                        x.get("chip_corp").and_then(|v| v.as_str()) == Some("nvidia")
                            && x.get("cpu_arch").and_then(|v| v.as_str()) == Some("x86")
                    })
                    .map(|x| {
                        let py = x
                            .get("python_version")
                            .and_then(|v| v.as_str())
                            .unwrap_or("");
                        let fw = x
                            .get("framework_name")
                            .and_then(|v| v.as_str())
                            .unwrap_or("");
                        let fv = x
                            .get("framework_version")
                            .and_then(|v| v.as_str())
                            .unwrap_or("");
                        let cu = x.get("cuda_version").and_then(|v| v.as_str()).unwrap_or("");
                        let label = if !py.is_empty() {
                            format!("{} {} · Python {} · CUDA {}", fw, fv, py, cu)
                        } else {
                            format!("{} {} (CUDA {})", fw, fv, cu)
                        };
                        json!({
                            "uuid": x.get("uuid"),
                            "name": label,
                            "framework": fw,
                            "version": fv,
                            "python": py,
                            "cuda": cu,
                            "chip_corp": x.get("chip_corp"),
                            "cpu_arch": x.get("cpu_arch"),
                        })
                    })
                    .collect();
                ctx.state.lock().unwrap()["images"] = Value::Array(imgs);
            }
        }
        Err(ex) => ctx.log(&format!("images error: {}", ex)),
    }
    // 3. 我的镜像(私有镜像 + 共享镜像 + 存储容量统计)
    let _ = private_images_once(ctx, sess, cfg);
    // 4. 社区热门镜像(CodeWithGPU 周榜)
    let _ = cg_images_search(ctx, sess, cfg, "");
}

pub fn private_images_once(ctx: &Ctx, sess: &Sessions, cfg: &Config) -> Result<Value, String> {
    let generation = sess.generation();
    let body = json!({
        "order_uuid": "",
        "date_from": "",
        "date_to": "",
        "page_index": 1,
        "page_size": 50
    });
    let d = sess.sub_api(cfg, "/api/v1/image/private/list", Some(&body))?;
    if d.get("code").and_then(|c| c.as_str()) == Some("Success") {
        let rows = d["data"]["list"].as_array().cloned().unwrap_or_default();
        let mapped: Vec<Value> = rows
            .into_iter()
            .filter(|x| {
                let corp = x["chip_corp"].as_str().unwrap_or("nvidia");
                let arch = x["cpu_arch"].as_str().unwrap_or("x86");
                (corp.is_empty() || corp == "nvidia") && (arch.is_empty() || arch == "x86")
            })
            .map(|x| {
                let size_gb =
                    ((x["size"].as_f64().unwrap_or(0.0) / 1073741824.0) * 100.0).round() / 100.0;
                json!({
                    "id": x.get("id"),
                    "image_uuid": x.get("image_uuid").or_else(|| x.get("uuid")),
                    "name": x.get("name"),
                    "size_gb": size_gb,
                    "status": x.get("status"),
                    "process_rate": x["process_info"]["current_rate"],
                    "share_image_type": x.get("share_image_type"),
                    "share_from_username": x.get("share_from_username"),
                    "image_source": x.get("image_source"),
                    "framework": x.get("framework"),
                    "python_v": x.get("python_v"),
                    "cuda_v": x.get("cuda_v"),
                    "chip_corp": x.get("chip_corp"),
                    "cpu_arch": x.get("cpu_arch"),
                    "cached_data_centers": x.get("cached_data_centers"),
                    "instance_uuid": x.get("instance_uuid"),
                    "created_at": x.get("created_at"),
                })
            })
            .collect();
        let mut st = ctx.state.lock().unwrap();
        if sess.generation() != generation {
            return Err("账号已切换".into());
        }
        st["private_images"] = Value::Array(mapped);
    }
    if let Ok(u) = sess.sub_api(cfg, "/api/v1/image/private/usage", Some(&json!({}))) {
        if u.get("code").and_then(|c| c.as_str()) == Some("Success") {
            let ud = &u["data"];
            let cur_gb = ((ud["current_usage"].as_f64().unwrap_or(0.0) / 1073741824.0) * 100.0)
                .round()
                / 100.0;
            let free_gb =
                ((ud["free_size"].as_f64().unwrap_or(0.0) / 1073741824.0) * 100.0).round() / 100.0;
            let pay_gb = ((cur_gb - free_gb).max(0.0) * 100.0).round() / 100.0;
            let mut st = ctx.state.lock().unwrap();
            if sess.generation() != generation {
                return Err("账号已切换".into());
            }
            st["private_image_usage"] = json!({
                "current_gb": cur_gb,
                "free_gb": free_gb,
                "pay_gb": pay_gb,
                "to_cost_yuan": ud.get("to_cost").and_then(|v| v.as_f64()).unwrap_or(0.0),
            });
        }
    }
    let snap = {
        let st = ctx.state.lock().unwrap();
        json!({
            "code": "Success",
            "list": st["private_images"].clone(),
            "usage": st["private_image_usage"].clone(),
        })
    };
    Ok(snap)
}

pub fn cg_images_search(
    ctx: &Ctx,
    sess: &Sessions,
    cfg: &Config,
    query: &str,
) -> Result<Value, String> {
    let q = query.trim();
    let d = if q.is_empty() {
        sess.sub_api(
            cfg,
            "/api/v1/image/codewithgpu/runtime_week",
            Some(&json!({"chip_corp": "nvidia", "cpu_arch": "x86"})),
        )?
    } else {
        sess.sub_api(
            cfg,
            "/api/v1/image/codewithgpu/list",
            Some(&json!({"reproduction_uuid": q, "chip_corp": "nvidia", "cpu_arch": "x86"})),
        )?
    };
    if d.get("code").and_then(|c| c.as_str()) != Some("Success") {
        return Ok(d);
    }
    let raw_arr = d
        .get("data")
        .and_then(|v| {
            v.as_array()
                .or_else(|| v.get("list").and_then(|l| l.as_array()))
        })
        .cloned()
        .unwrap_or_default();
    let mut items: Vec<Value> = Vec::new();
    for x in raw_arr {
        let corp = x["chip_corp"].as_str().unwrap_or("nvidia");
        let arch = x["cpu_arch"].as_str().unwrap_or("x86");
        if (!corp.is_empty() && corp != "nvidia") || (!arch.is_empty() && arch != "x86") {
            continue;
        }
        let entity_uuid = x["entity_uuid"]
            .as_str()
            .or_else(|| x["uuid"].as_str())
            .unwrap_or("");
        let ver = x["version"].as_str().unwrap_or("");
        let full_uuid = if entity_uuid.contains(":v") || ver.is_empty() {
            entity_uuid.to_string()
        } else {
            format!("{}:v{}", entity_uuid, ver)
        };
        if full_uuid.is_empty() {
            continue;
        }
        let id = x["image_id"]
            .as_i64()
            .or_else(|| x["id"].as_i64())
            .unwrap_or(0);
        let size_gb =
            ((x["public_image_size"].as_f64().unwrap_or(0.0) / 1073741824.0) * 10.0).round() / 10.0;
        items.push(json!({
            "reproduction_uuid": full_uuid,
            "reproduction_id": id,
            "uuid": entity_uuid,
            "version": ver,
            "describe": x.get("describe").or_else(|| x.get("summary")),
            "username": x.get("username"),
            "framework": x.get("framework"),
            "framework_v": x.get("framework_v"),
            "cuda_v": x.get("cuda_v"),
            "size_gb": size_gb,
            "reproduce_count": x.get("reproduce_count"),
        }));
    }
    if q.is_empty() && !items.is_empty() {
        ctx.state.lock().unwrap()["cg_images"] = Value::Array(items.clone());
    }
    Ok(json!({"code": "Success", "list": items}))
}

pub fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

// ---------------------------------------------------------------- grabber

/// AutoDL 主机租用规则校验(BaseN 起租 / UnitN 倍数整租)
pub fn rent_mode_allows(rent_mode: &str, idle: i64, req_gpu: i64) -> bool {
    if req_gpu < 1 || idle < req_gpu {
        return false;
    }
    let rm = rent_mode.trim();
    if rm.is_empty() {
        return true;
    }
    let digits: String = rm.chars().filter(|c| c.is_ascii_digit()).collect();
    let n = digits.parse::<i64>().unwrap_or(1).max(1);
    if rm.starts_with("Base") {
        // 当空闲卡数 >= N 时至少 N 卡起租; 空闲卡数 < N 时平台放行剩余空闲卡数
        if idle >= n {
            req_gpu >= n
        } else {
            true
        }
    } else if rm.starts_with("Unit") {
        // 当空闲卡数 >= N 时必须按 N 的整数倍租用
        if idle >= n {
            req_gpu >= n && req_gpu % n == 0
        } else {
            true
        }
    } else {
        true
    }
}

pub(crate) struct GrabFilter {
    pub(crate) gpus: Vec<String>,
    pub(crate) prefer_price: bool,
    pub(crate) max_price: Option<f64>,
    pub(crate) gpu_num: i64,
    pub(crate) regions: Vec<String>,
    pub(crate) expand_data_disk_gb: i64,
    pub(crate) mount_net_disk: bool,
}

impl GrabFilter {
    pub(crate) fn from_task(t: &Value) -> Self {
        let has_target_machine = t["machine_id"]
            .as_str()
            .is_some_and(|s| !s.trim().is_empty());
        let arr_gpus: Vec<String> = t
            .get("gpus")
            .and_then(|v| v.as_array())
            .map(|a| {
                a.iter()
                    .filter_map(|x| x.as_str().map(|s| s.trim().to_string()))
                    .filter(|s| !s.is_empty())
                    .collect()
            })
            .unwrap_or_default();

        let gpus = if !arr_gpus.is_empty() {
            if arr_gpus.iter().any(|g| g == "all") {
                vec!["all".into()]
            } else {
                arr_gpus
            }
        } else {
            let single = t["gpu"].as_str().unwrap_or("");
            match single {
                "all" => vec!["all".into()],
                "" | "any" if has_target_machine => vec!["all".into()],
                "" | "any" => vec!["RTX 4090D".into(), "RTX 4090".into()],
                other => vec![other.to_string()],
            }
        };

        Self {
            gpus,
            prefer_price: t["prefer_order"].as_str() == Some("price"),
            max_price: t["max_price"].as_f64().filter(|&p| p > 0.0),
            gpu_num: t["gpu_num"].as_i64().unwrap_or(1).max(1),
            regions: t["regions"]
                .as_array()
                .map(|a| {
                    a.iter()
                        .filter_map(|r| r.as_str().map(String::from))
                        .collect()
                })
                .filter(|v: &Vec<String>| !v.is_empty())
                .unwrap_or_else(|| vec!["all".into()]),
            expand_data_disk_gb: t["expand_data_disk_gb"].as_i64().unwrap_or(0).max(0),
            mount_net_disk: t["mount_net_disk"].as_bool().unwrap_or(false),
        }
    }

    pub(crate) fn is_all_gpus(&self) -> bool {
        self.gpus.first().map(|g| g == "all").unwrap_or(false)
    }

    pub(crate) fn gpu_priority(&self, gpu: &str) -> usize {
        if self.is_all_gpus() {
            return 0;
        }
        self.gpus
            .iter()
            .position(|g| g == gpu)
            .unwrap_or(self.gpus.len())
    }

    pub(crate) fn matches(&self, c: &Value) -> bool {
        let region_ok = self.regions.first().map(|r| r == "all").unwrap_or(false)
            || self
                .regions
                .contains(&c["region_sign"].as_str().unwrap_or("").to_string());
        let cgpu = c["gpu"].as_str().unwrap_or("");
        let gpu_ok =
            !cgpu.is_empty() && (self.is_all_gpus() || self.gpus.iter().any(|g| g == cgpu));
        let price_ok = match self.max_price {
            Some(max_p) => c
                .get("price_hour_per_gpu")
                .and_then(|v| v.as_f64())
                .is_none_or(|p| p <= max_p + 1e-6),
            None => true,
        };
        let disk_ok = self.expand_data_disk_gb <= 0
            || c.get("expand_disk_gb")
                .and_then(|v| v.as_i64())
                .unwrap_or(0)
                >= self.expand_data_disk_gb;
        let net_disk_ok =
            !self.mount_net_disk || c.get("mount_net_disk").and_then(|v| v.as_bool()) == Some(true);
        let idle_n = c["idle"].as_i64().unwrap_or(0);
        let rent_mode_ok =
            rent_mode_allows(c["rent_mode"].as_str().unwrap_or(""), idle_n, self.gpu_num);
        region_ok
            && gpu_ok
            && price_ok
            && disk_ok
            && net_disk_ok
            && rent_mode_ok
            && rentable_slots(
                &c["on_line"],
                &c["idle"],
                &c["max_inst"],
                &c["binding"],
                self.gpu_num,
            )
            .is_some()
    }
}

fn market_snapshot(ctx: &Ctx) -> Vec<Value> {
    ctx.state.lock().unwrap()["market"]["list"]
        .as_array()
        .cloned()
        .unwrap_or_default()
}

fn refresh_grab_market(ctx: &Ctx, sess: &Sessions, cfg: &Config) -> Result<Vec<Value>, String> {
    ctx.state.lock().unwrap()["market"]["scanning"] = json!(true);
    match market_scan(ctx, sess, cfg) {
        Ok(()) => Ok(market_snapshot(ctx)),
        Err(ex) => {
            let mut st = ctx.state.lock().unwrap();
            st["market"] = json!({"list":[],"total_idle":0,"total_idle_4090":0,"total_idle_4090d":0,"scanning":false,"paused":false});
            st["market"]["error"] = json!(ex.chars().take(150).collect::<String>());
            Err(ex)
        }
    }
}

fn task_is_waiting(ctx: &Ctx, tid: i64) -> bool {
    ctx.state.lock().unwrap()["grab_tasks"]
        .as_array()
        .map(|a| {
            a.iter()
                .any(|t| t["id"].as_i64() == Some(tid) && t["status"].as_str() == Some("waiting"))
        })
        .unwrap_or(false)
}

fn update_waiting_task(ctx: &Ctx, tid: i64, update: impl FnOnce(&mut Value)) {
    let mut st = ctx.state.lock().unwrap();
    if let Some(task) = st["grab_tasks"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .find(|t| t["id"].as_i64() == Some(tid))
    {
        if task["status"].as_str() == Some("waiting") {
            update(task);
        }
    }
}

/// 下单时平台提示库存/显卡数量已变: 属于竞态, 不是配置错误, 应重新扫描后重试
fn is_transient_stock_error(code: &str, msg: &str) -> bool {
    code == "MachineGpuNumUpdateFailed"
        || msg.contains("库存发生变更")
        || msg.contains("刷新后重新选择")
        || msg.contains("GPU库存")
}

fn candidate_list(market: &[Value], filter: &GrabFilter, blocked: &Value) -> Vec<Value> {
    let mut out: Vec<Value> = market
        .iter()
        .filter(|c| {
            let mid = c["machine_id"].as_str().unwrap_or("");
            !mid.is_empty() && filter.matches(c) && blocked.get(mid).is_none()
        })
        .cloned()
        .collect();
    out.sort_by(|a, b| {
        let pa = filter.gpu_priority(a["gpu"].as_str().unwrap_or(""));
        let pb = filter.gpu_priority(b["gpu"].as_str().unwrap_or(""));
        let pra = a["price_hour_per_gpu"].as_f64().unwrap_or(0.0);
        let prb = b["price_hour_per_gpu"].as_f64().unwrap_or(0.0);
        let ida = a["idle"].as_i64().unwrap_or(0);
        let idb = b["idle"].as_i64().unwrap_or(0);
        if filter.prefer_price {
            pra.partial_cmp(&prb)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then(pa.cmp(&pb))
                .then(idb.cmp(&ida))
        } else {
            pa.cmp(&pb)
                .then(idb.cmp(&ida))
                .then(pra.partial_cmp(&prb).unwrap_or(std::cmp::Ordering::Equal))
        }
    });
    out
}

fn grab_round(ctx: &Ctx, sess: &Sessions, cfg: &Config, market: &[Value]) {
    process_verified(
        ctx,
        market,
        |cand, filter| fresh_sweep_find(sess, cfg, cand, filter),
        |req| api::create_order_once(ctx, sess, cfg, req),
    );
}

/// 下单前复核: 动态列表排序会漂移, 机器可能不在原页。
/// 按候选机所属卡型重新分页扫全列表, 直到累计行数达到平台报告总数; 全列表唯一出现且条件仍满足才算通过。
fn fresh_sweep_find(sess: &Sessions, cfg: &Config, cand: &Value, filter: &GrabFilter) -> bool {
    let mid = cand["machine_id"].clone();
    let verify_specs: Vec<String> = cand["gpu"]
        .as_str()
        .filter(|s| !s.is_empty())
        .map(|g| vec![g.to_string()])
        .unwrap_or_default();
    let verify_regions: Vec<String> = cand["region_sign"]
        .as_str()
        .filter(|s| !s.is_empty())
        .map(|r| vec![r.to_string()])
        .unwrap_or_else(default_public_region_signs);
    let verify_opts = ManualScanOpts {
        specs: verify_specs,
        regions: verify_regions.clone(),
        ..Default::default()
    };
    let mut found: Option<Value> = None;
    let mut seen: i64 = 0;
    for page in 1..=MARKET_PAGE_LIMIT {
        let d = match market_page_opts_regions(sess, cfg, &verify_opts, &verify_regions, page) {
            Ok(d) => d,
            Err(_) => return false, // 复核读不全就不下单
        };
        let rows = match d["list"].as_array() {
            Some(r) => r.clone(),
            None => return false,
        };
        for x in &rows {
            if x["machine_id"] == mid {
                if found.is_some() {
                    return false; // 全列表重复出现, 复核失败
                }
                found = Some(x.clone());
            }
        }
        seen += rows.len() as i64;
        let total = d["result_total"].as_i64().unwrap_or(0);
        if rows.is_empty() || (total > 0 && seen >= total) {
            break;
        }
    }
    let Some(x) = found else {
        return false; // 复核时机器已不在可租列表(被抢走/下架)
    };
    // 复用 fresh_match 的条件判断: 单行列表即"唯一出现"
    fresh_match(&json!({"list": [x]}), cand, filter)
}

fn fresh_match(d: &Value, cand: &Value, filter: &GrabFilter) -> bool {
    let Some(rows) = d["list"].as_array() else {
        return false;
    };
    let mut matching = rows
        .iter()
        .filter(|x| x["machine_id"] == cand["machine_id"]);
    let Some(x) = matching.next() else {
        return false;
    };
    let disk_ok = filter.expand_data_disk_gb <= 0
        || (x["max_data_disk_expand_size"].as_i64().unwrap_or(0) / api::BYTES_PER_GB)
            >= filter.expand_data_disk_gb;
    let net_disk_ok = !filter.mount_net_disk || x["mount_net_disk"].as_bool() == Some(true);
    let rent_mode_ok = rent_mode_allows(
        x["rent_mode"].as_str().unwrap_or(""),
        x["gpu_idle_num"].as_i64().unwrap_or(0),
        filter.gpu_num,
    );
    matching.next().is_none()
        && x["gpu_name"] == cand["gpu"]
        && x["region_sign"] == cand["region_sign"]
        && disk_ok
        && net_disk_ok
        && rent_mode_ok
        && rentable_slots(
            &x["on_line"],
            &x["gpu_idle_num"],
            &x["max_instance_num"],
            &x["binding_instance_num"],
            filter.gpu_num,
        )
        .is_some_and(|s| {
            s >= cand["max_inst"].as_i64().unwrap_or(0) - cand["binding"].as_i64().unwrap_or(0)
        })
}

#[cfg(test)]
fn process_snapshot(
    ctx: &Ctx,
    market: &[Value],
    mut submit: impl FnMut(&str, i64, &str, &str) -> Result<Value, String>,
) {
    process_verified(
        ctx,
        market,
        |_, _| true,
        |req| {
            submit(
                &req.machine_id,
                req.gpu_num,
                &req.base_image_uuid,
                &req.instance_name,
            )
        },
    );
}

fn process_verified(
    ctx: &Ctx,
    market: &[Value],
    mut verify: impl FnMut(&Value, &GrabFilter) -> bool,
    mut submit: impl FnMut(&api::CreateOrderReq) -> Result<Value, String>,
) {
    let tasks: Vec<Value> = {
        let st = ctx.state.lock().unwrap();
        st["grab_tasks"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|t| t["status"].as_str() == Some("waiting"))
            .cloned()
            .collect()
    };
    // 每份快照最多提交一笔，任何提交之后都等待新扫描。

    for t in &tasks {
        let tid = t["id"].as_i64().unwrap_or(0);
        if !task_is_waiting(&ctx, tid) {
            continue;
        }
        let filter = GrabFilter::from_task(t);
        {
            let cands = candidate_list(
                market,
                &filter,
                &ctx.state.lock().unwrap()["inventory_blocks"],
            );
            let target = t["machine_id"].as_str();
            let cand = match cands
                .into_iter()
                .find(|c| target.is_none() || c["machine_id"].as_str() == target)
            {
                Some(c) => c,
                None => {
                    let matching = market.iter().filter(|c| filter.matches(c)).count();
                    update_waiting_task(&ctx, tid, |task| {
                        task["last_msg"] = if matching == 0 {
                            json!("无已验证且满足任务条件的候选：官网禁租、字段未验证或满租未解封均排除；仅监测，不下单")
                        } else {
                            json!(format!("{} 台候选本轮已复核或正在退避，等待刷新", matching))
                        };
                    });
                    if target.is_some() && ctx.state.lock().unwrap()["market"]["complete"] != false
                    {
                        update_waiting_task(ctx, tid, |task| {
                            task["status"] = json!("stopped");
                            task["last_msg"] = json!("所选机器本轮不可租，未下单");
                        });
                        ctx.save_state();
                    }
                    continue;
                }
            };

            if !verify(&cand, &filter) {
                update_waiting_task(ctx, tid, |task| {
                    task["last_msg"] = json!("同机最新记录未通过复核，等待下一轮，不下单")
                });
                return;
            }
            let alias = cand["alias"].as_str().unwrap_or("").to_string();
            let region = cand["region"].as_str().unwrap_or("").to_string();
            let idle = cand["idle"].as_i64().unwrap_or(0);
            let mid = cand["machine_id"].as_str().unwrap_or("").to_string();
            let mut claimed = false;
            update_waiting_task(ctx, tid, |task| {
                claimed = true;
                task["status"] = json!("stopped");
                task["needs_review"] = json!(true);
                task["attempt_machine"] = json!(mid);
                task["attempt_alias"] = json!(alias);
                task["tries"] = json!(task["tries"].as_i64().unwrap_or(0) + 1);
                task["last_try"] = json!(now_hms());
                task["last_msg"] = json!(format!(
                    "新鲜卡市候选 {}({}, 空闲{})，发起下单…",
                    alias, region, idle
                ));
            });

            if !claimed {
                continue;
            }
            if let Err(e) = ctx.persist_state() {
                ctx.event(
                    "error",
                    &format!("任务#{} 无法保存下单标记，未下单: {}", tid, e),
                );
                return;
            }
            let order_req = api::CreateOrderReq::from_task_and_machine(t, &mid, filter.gpu_num);
            let d = match submit(&order_req) {
                Ok(d) => d,
                Err(ex) => json!({"code": "NetworkError", "msg": ex}),
            };
            let code = d["code"].as_str().unwrap_or("").to_string();
            if let Some(ruuid) = d["data"]
                .as_str()
                .filter(|u| code == "Success" && !u.is_empty())
            {
                {
                    let mut st = ctx.state.lock().unwrap();
                    if let Some(task) = st["grab_tasks"]
                        .as_array_mut()
                        .unwrap()
                        .iter_mut()
                        .find(|x| x["id"].as_i64() == Some(tid))
                    {
                        task["needs_review"] = json!(false);
                        task["status"] = json!("success");
                        task["result_uuid"] = json!(ruuid);
                        task["result_alias"] = json!(alias);
                        task["matched_gpu"] = cand["gpu"].clone();
                        task["matched_region"] = cand["region"].clone();
                        task["rent_at"] = json!(now_secs());
                        task["last_msg"] = json!(format!(
                            "抢到 {}({} · {}) x{} 卡",
                            alias,
                            region,
                            cand["gpu"].as_str().unwrap_or(""),
                            filter.gpu_num
                        ));
                    }
                }
                if t["acceptance_shutdown"] == true {
                    let mut st = ctx.state.lock().unwrap();
                    if let Some(task) = st["grab_tasks"]
                        .as_array_mut()
                        .unwrap()
                        .iter_mut()
                        .find(|x| x["id"] == tid)
                    {
                        task["acceptance_phase"] = json!("await_running");
                        task["matched_gpu"] = cand["gpu"].clone();
                        task["matched_region"] = cand["region_sign"].clone();
                        task["last_msg"] = json!("已获订单 UUID，等待确认 running 后关机");
                    }
                    drop(st);
                    ctx.save_state();
                    if let Some(thread) = INSTANCE_REFRESH.get() {
                        thread.unpark();
                    }
                    break;
                }
                if let Some(thread) = INSTANCE_REFRESH.get() {
                    thread.unpark();
                }
                let matched_gpu_str = cand["gpu"].as_str().unwrap_or("");
                ctx.event(
                    "grab",
                    &format!(
                        "任务#{} 抢到 {}({} · {}) {} 卡! 实例 {} 已创建并提交开机, 启动成功后才开始计费",
                        tid,
                        alias,
                        region,
                        matched_gpu_str,
                        filter.gpu_num,
                        ruuid.chars().take(14).collect::<String>()
                    ),
                );
                crate::state::NOTIFY_TX.lock().ok().and_then(|tx| tx.as_ref().map(|tx| {
                        let _ = tx.send(json!({
                            "title": format!("🎉 抢到卡了! {} · {}", alias, matched_gpu_str),
                            "text": format!("任务#{} 在 {} 抢到 {} 张 {}\n实例已创建并提交开机, 启动成功后才开始计费\n实例 uuid: {}",
                                tid, region, filter.gpu_num, matched_gpu_str, ruuid),
                        }));
                    }));
                break;
            }

            let msg = d["msg"]
                .as_str()
                .or_else(|| d["code"].as_str())
                .unwrap_or("")
                .to_string();
            if code == "TORecharge" {
                let mut st = ctx.state.lock().unwrap();
                if let Some(task) = st["grab_tasks"]
                    .as_array_mut()
                    .unwrap()
                    .iter_mut()
                    .find(|x| x["id"].as_i64() == Some(tid))
                {
                    task["status"] = json!("stopped");
                    task["needs_review"] = json!(false);
                    task["last_msg"] = json!(format!(
                        "余额不足, 已自动停止: {}",
                        msg.chars().take(80).collect::<String>()
                    ));
                }
                drop(st);
                ctx.event("grab", &format!("任务#{} 余额不足, 自动停止", tid));
                break;
            }
            let inventory = code == "BadRequest" && msg == "当前主机已满租，请更换其它主机";
            // 扫描与下单之间库存/显卡数变化: 属于竞态, 未创建实例, 下一轮重新扫描再试
            let transient = !inventory && is_transient_stock_error(&code, &msg);
            // 平台明确返回业务错误 => 未创建实例; 网络错误/无 code => 结果不明, 必须人工核对
            let uncertain = code.is_empty() || code == "NetworkError";
            let mut st = ctx.state.lock().unwrap();
            if inventory {
                st["inventory_blocks"][&mid] = json!(
                    cand["max_inst"].as_i64().unwrap_or(0) - cand["binding"].as_i64().unwrap_or(0)
                );
            }
            if inventory || transient {
                if let Some(rows) = st["market"]["list"].as_array_mut() {
                    rows.retain(|r| r["machine_id"] != mid.as_str());
                }
            }
            if let Some(task) = st["grab_tasks"]
                .as_array_mut()
                .unwrap()
                .iter_mut()
                .find(|x| x["id"] == tid)
            {
                if inventory || transient {
                    task["needs_review"] = json!(false);
                    if transient || target.is_none() {
                        task["status"] = json!("waiting");
                    }
                    task["last_msg"] = json!(if transient {
                        "GPU 库存/数量在扫描后发生变化，本轮放弃，等待下一次扫描重试"
                    } else {
                        "库存拒绝，本轮不换机，等待下一次扫描"
                    });
                } else if uncertain {
                    task["last_msg"] = json!(format!(
                        "下单结果不确定，已停止并等待核对：{} {}",
                        code, msg
                    ));
                } else {
                    task["needs_review"] = json!(false);
                    task["last_msg"] = json!(format!(
                        "平台明确拒绝（未创建实例），任务已停止：{} {}",
                        code, msg
                    ));
                }
            }
            break;
        }
    }
    if !tasks.is_empty() {
        ctx.save_state();
    }
}

#[cfg(test)]
mod grab_tests {
    use super::*;

    #[test]
    fn snapshot_separates_secrets_and_only_keeps_current_instances() {
        let row = json!({"uuid":"demo-inst-1","root_password":"private-pass",
            "jupyter_token":"private-token","jupyter_domain":"demo.example.com"});
        let (list, vault) = instance_snapshot(&[row]);
        let state = serde_json::to_string(&list).unwrap();
        for secret in [
            "private-pass",
            "private-token",
            "jupyter_url",
            "autopanel_url",
            "root_password",
        ] {
            assert!(!state.contains(secret));
        }
        assert_eq!(list[0]["has_jupyter"], true);
        assert_eq!(list[0]["has_autopanel"], true);
        let cred = &vault["demo-inst-1"];
        assert_eq!(cred["root_password"], "private-pass");
        assert!(cred["jupyter_url"]
            .as_str()
            .unwrap()
            .contains("token=private-token"));
        assert!(cred["autopanel_url"]
            .as_str()
            .unwrap()
            .contains("token=private-token"));
        let (list, vault) = instance_snapshot(&[json!({"uuid":"demo-inst-2"})]);
        assert!(!vault.contains_key("demo-inst-1"));
        assert_eq!(list[0]["has_jupyter"], false);
        assert_eq!(list[0]["has_autopanel"], false);
    }

    #[test]
    fn market_956_rows_cross_old_limit() {
        let mut p = MarketPages::default();
        for i in 0..20 {
            let rows: Vec<_> = (i * 50..((i + 1) * 50).min(956))
                .map(|j| json!({"machine_id":j.to_string()}))
                .collect();
            assert_eq!(
                p.ingest(i + 1, &json!({"list":rows,"result_total":956})),
                i == 19
            );
        }
        assert!(p.complete);
        assert_eq!(p.latest.len(), 956);
    }

    #[test]
    fn partial_uses_latest_record_and_cannot_prove_absence() {
        let mut p = MarketPages::default();
        assert!(!p.ingest(
            1,
            &json!({"list":[{"machine_id":"a","on_line":2}],"result_total":4})
        ));
        assert!(p.ingest(
            2,
            &json!({"list":[{"machine_id":"a","on_line":3},{"machine_id":"b"}],"result_total":3})
        ));
        assert!(!p.complete);
        assert_eq!(p.latest["a"].1["on_line"], 3);
        assert_eq!(p.latest.len(), 2);
    }

    #[test]
    fn fresh_page_rejects_missing_duplicate_or_sold_out_machine() {
        let c = machine("a", "west", "RTX 4090", 2);
        let f = GrabFilter::from_task(&json!({"gpu_num":2}));
        let mut row = json!({"machine_id":"a","gpu_name":"RTX 4090","region_sign":"west","on_line":2,"gpu_idle_num":2,"max_instance_num":4,"binding_instance_num":1});
        assert!(fresh_match(&json!({"list":[row]}), &c, &f));
        assert!(!fresh_match(&json!({"list":[]}), &c, &f));
        assert!(!fresh_match(&json!({"list":[row,row]}), &c, &f));
        row["binding_instance_num"] = json!(4);
        assert!(!fresh_match(&json!({"list":[row]}), &c, &f));
    }

    #[test]
    #[ignore = "仅在明确授权的真实子账号只读核对时执行"]
    fn two_readonly_market_rounds() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("dist");
        let cfg = crate::api::load_config(&root)
            .unwrap()
            .expect("需要已授权子账号");
        let ctx = Ctx::new(
            std::env::temp_dir().join(format!("autodl-market-probe-{}", std::process::id())),
        );
        let persisted: Value =
            serde_json::from_slice(&std::fs::read(root.join("guard_state.json")).unwrap()).unwrap();
        if let Some(b) = persisted.get("inventory_blocks") {
            ctx.state.lock().unwrap()["inventory_blocks"] = b.clone();
        }
        if let Some(s) = persisted["settings"]["specs"].as_array() {
            ctx.state.lock().unwrap()["settings"]["specs"] = json!(s);
        }
        let sess = Sessions::new();
        for i in 1..=2 {
            let start = std::time::Instant::now();
            market_scan(&ctx, &sess, &cfg).expect("只读市场扫描未完成");
            let st = ctx.state.lock().unwrap();
            let m = &st["market"];
            println!(
                "轮={} 页统计={} 唯一={} 候选={} 完整={} 毫秒={}",
                i,
                m["pages"],
                m["unique"],
                m["list"].as_array().unwrap().len(),
                m["complete"],
                start.elapsed().as_millis()
            );
            drop(st);
            if i == 1 {
                std::thread::sleep(Duration::from_secs(15).saturating_sub(start.elapsed()));
            }
        }
    }

    fn machine(mid: &str, region: &str, gpu: &str, idle: i64) -> Value {
        json!({"machine_id": mid, "region_sign": region, "gpu": gpu, "idle": idle,
               "on_line": 2, "max_inst": 4, "binding": 1, "price_hour_per_gpu": 1.5})
    }

    #[test]
    fn candidate_must_match_task_and_instance_slots() {
        let filter = GrabFilter::from_task(&json!({
            "gpu": "any",
            "gpu_num": 4,
            "regions": ["west-B"]
        }));
        assert!(filter.matches(&machine("a", "west-B", "RTX 4090D", 4)));
        assert!(!filter.matches(&machine("b", "west-C", "RTX 4090D", 4)));
        assert!(!filter.matches(&machine("c", "west-B", "RTX 4090D", 3)));
        assert!(!filter.matches(&machine("d", "west-B", "RTX 3090", 4)));
        let mut full = machine("e", "west-B", "RTX 4090D", 4);
        full["binding"] = json!(4);
        assert!(!filter.matches(&full));
    }

    #[test]
    fn candidates_skip_inventory_blocks() {
        let filter = GrabFilter::from_task(&json!({
            "gpu": "any",
            "gpu_num": 1,
            "regions": ["all"]
        }));
        let market = vec![
            machine("a", "west-B", "RTX 4090", 2),
            machine("b", "west-B", "RTX 4090D", 1),
        ];
        let cands = candidate_list(&market, &filter, &json!({"a":3}));
        assert_eq!(cands.len(), 1);
        assert_eq!(cands[0]["machine_id"], "b");
        assert!(candidate_list(&market, &filter, &json!({"a":3,"b":3})).is_empty());
    }

    #[test]
    fn fresh_round_only_and_no_replay_after_restart() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("target")
            .join(format!(
                "offline-grab-{}-{}",
                std::process::id(),
                chrono::Utc::now().timestamp_micros()
            ));
        let ctx = Ctx::new(path.clone());
        ctx.state.lock().unwrap()["grab_tasks"] =
            json!([{ "id":1, "status":"waiting", "regions":["A"], "gpu_num":2 }]);
        let a = machine("a", "A", "RTX 4090D", 3);
        let b = machine("b", "A", "RTX 4090", 2);
        process_snapshot(
            &ctx,
            &[machine("bad", "B", "RTX 4090D", 8)],
            |_, _, _, _| panic!("不匹配不能下单"),
        );
        let mut sent = Vec::new();
        process_snapshot(&ctx, &[a.clone(), b.clone()], |mid, _, _, _| {
            sent.push(mid.to_owned());
            Ok(json!({"code":"BadRequest", "msg":"当前主机已满租，请更换其它主机"}))
        });
        assert_eq!(sent, ["a"]);
        process_snapshot(&ctx, &[], |_, _, _, _| panic!("不能复用旧库存"));
        process_snapshot(&ctx, &[a, b.clone()], |mid, _, _, _| {
            let disk: Value =
                serde_json::from_slice(&std::fs::read(path.join("guard_state.json")).unwrap())
                    .unwrap();
            assert_eq!(disk["grab_tasks"][0]["status"], "stopped");
            sent.push(mid.to_owned());
            Err("超时".into())
        });
        assert_eq!(sent, ["a", "b"]);
        let restored = Ctx::new(path.clone());
        restored.load_state();
        assert_eq!(
            restored.state.lock().unwrap()["grab_tasks"][0]["needs_review"],
            true
        );
        process_snapshot(&restored, &[b], |_, _, _, _| panic!("重启不得重发"));
        std::fs::remove_dir_all(path).unwrap();
    }

    #[test]
    fn acceptance_only_powers_off_returned_uuid_after_running() {
        let mut t = json!({"acceptance_shutdown":true,"status":"success","result_uuid":"new","acceptance_phase":"await_running"});
        let old = json!({"uuid":"old","status":"running"});
        let run = json!({"uuid":"new","status":"running"});
        let stop = json!({"uuid":"new","status":"stopped"});
        assert_eq!(acceptance_step(&mut t, &[old, stop.clone()]), None);
        assert_eq!(acceptance_step(&mut t, &[run.clone(), run.clone()]), None);
        assert_eq!(
            acceptance_step(&mut t, &[run.clone()]).as_deref(),
            Some("new")
        );
        t["off_accepted"] = json!(true);
        assert_eq!(acceptance_step(&mut t, &[run.clone()]), None);
        assert_eq!(acceptance_step(&mut t, &[stop]), None);
        assert_eq!(t["acceptance_phase"], "verified_stopped");
        assert_eq!(acceptance_step(&mut t, &[run]), None);
    }

    #[test]
    fn unchanged_refusal_survives_until_slot_gain_or_complete_absence() {
        let mut blocks = serde_json::Map::new();
        blocks.insert("a".into(), json!(3));
        let present = HashSet::from(["a".to_owned()]);
        finish_complete_scan(&mut blocks, &present);
        assert!(!slot_recheck(&mut blocks, "a", 3));
        assert!(!slot_recheck(&mut blocks, "a", 2));
        assert!(slot_recheck(&mut blocks, "a", 4));
        blocks.insert("a".into(), json!(3));
        finish_complete_scan(&mut blocks, &HashSet::new());
        assert!(slot_recheck(&mut blocks, "a", 3));
    }

    #[test]
    fn historical_machine_and_unknown_fields_are_not_rentable() {
        for online in [
            json!(0),
            json!(1),
            json!(3),
            json!(4),
            json!(5),
            json!(6),
            json!(99),
            json!("2"),
            Value::Null,
        ] {
            assert_eq!(
                rentable_slots(&online, &json!(12), &json!(139), &json!(92), 4),
                None
            );
        }
        for binding in [Value::Null, json!(-1), json!(139), json!("92")] {
            assert_eq!(
                rentable_slots(&json!(2), &json!(12), &json!(139), &binding, 4),
                None
            );
        }
        assert_eq!(
            rentable_slots(&json!(2), &json!(1), &json!(180), &json!(174), 1),
            Some(6)
        );
    }

    #[test]
    fn multi_gpu_filter_priority_price_cap_and_all_mode() {
        let mut m_3090 = machine("m3090", "west-B", "RTX 3090", 4);
        m_3090["price_hour_per_gpu"] = json!(1.39);
        let mut m_4090 = machine("m4090", "west-B", "RTX 4090", 2);
        m_4090["price_hour_per_gpu"] = json!(1.98);
        let mut m_5090 = machine("m5090", "west-B", "RTX 5090", 1);
        m_5090["price_hour_per_gpu"] = json!(3.14);
        let mut m_a800 = machine("ma800", "nm-A1", "A800-80GB", 2);
        m_a800["price_hour_per_gpu"] = json!(5.88);
        let market = vec![m_3090, m_4090, m_5090, m_a800];

        // 1) 按勾选先后顺序优先: RTX 5090 > RTX 4090 > RTX 3090
        let f_order = GrabFilter::from_task(&json!({
            "gpus": ["RTX 5090", "RTX 4090", "RTX 3090"],
            "prefer_order": "gpu_order",
            "gpu_num": 1,
            "regions": ["west-B"]
        }));
        let cands = candidate_list(&market, &f_order, &json!({}));
        assert_eq!(cands.len(), 3);
        assert_eq!(cands[0]["gpu"], "RTX 5090");
        assert_eq!(cands[1]["gpu"], "RTX 4090");
        assert_eq!(cands[2]["gpu"], "RTX 3090");

        // 2) 低价优先 + 单卡限价 <= 2.50: 排除 3.14 的 5090, 1.39 的 3090 排第一
        let f_price = GrabFilter::from_task(&json!({
            "gpus": ["RTX 5090", "RTX 4090", "RTX 3090"],
            "prefer_order": "price",
            "max_price": 2.50,
            "gpu_num": 1,
            "regions": ["all"]
        }));
        let cands_p = candidate_list(&market, &f_price, &json!({}));
        assert_eq!(cands_p.len(), 2);
        assert_eq!(cands_p[0]["gpu"], "RTX 3090");
        assert_eq!(cands_p[1]["gpu"], "RTX 4090");

        // 3) 不限卡型 ["all"] 可匹配 A800-80GB 等任意卡型
        let f_all = GrabFilter::from_task(&json!({
            "gpus": ["all"],
            "gpu_num": 2,
            "regions": ["nm-A1"]
        }));
        let cands_all = candidate_list(&market, &f_all, &json!({}));
        assert_eq!(cands_all.len(), 1);
        assert_eq!(cands_all[0]["gpu"], "A800-80GB");

        // 4) 指定单机租用非 4090 机器(如 A800)自动放行卡型
        let f_target = GrabFilter::from_task(&json!({
            "machine_id": "ma800",
            "gpu_num": 2
        }));
        assert!(f_target.matches(&market[3]));
    }

    #[test]
    fn active_grab_specs_unions_waiting_tasks_and_expands_all() {
        let st = json!({
            "settings": {"specs": ["RTX 4090D"]},
            "grab_tasks": [
                {"id": 1, "status": "waiting", "gpus": ["RTX 5090", "RTX 4090"]},
                {"id": 2, "status": "stopped", "gpus": ["H20-NVLink"]},
                {"id": 3, "status": "waiting", "gpus": ["RTX 4090", "RTX 3090"]}
            ]
        });
        assert_eq!(
            active_grab_specs(&st),
            vec!["RTX 5090", "RTX 4090", "RTX 3090"]
        );
        let st_all = json!({
            "grab_tasks": [
                {"id": 1, "status": "waiting", "gpus": ["RTX 5090"]},
                {"id": 2, "status": "waiting", "gpus": ["all"]}
            ]
        });
        assert!(active_grab_specs(&st_all).is_empty());
    }

    #[test]
    fn manual_guards_extend_and_override_task_guards() {
        let st = json!({
            "settings": {
                "manual_guards": {
                    "u1": false,
                    "u_manual": true
                }
            },
            "grab_tasks": [
                {"id": 1, "status": "success", "guard": true, "result_uuid": "u1"},
                {"id": 2, "status": "success", "guard": true, "result_uuid": "u2"}
            ]
        });
        assert_eq!(
            guard_targets(&st),
            vec![(2, "u2".to_string()), (0, "u_manual".to_string())]
        );
    }
}

// ---------------------------------------------------------------- watchdog
fn watch_obj(st: &mut Value) -> &mut serde_json::Map<String, Value> {
    if !st["watch"].is_object() {
        st["watch"] = json!({});
    }
    st["watch"].as_object_mut().unwrap()
}

fn ssh_port_of(c: &Value) -> Option<u16> {
    let p = match &c["ssh_port"] {
        Value::Number(n) => n.as_i64(),
        Value::String(s) => s.trim().parse::<i64>().ok(),
        _ => None,
    }?;
    u16::try_from(p).ok().filter(|p| *p > 0)
}

fn effective_idle_minutes(s: &Value) -> i64 {
    s["idle_minutes"].as_i64().unwrap_or(15).clamp(1, 1440)
}

fn effective_interval(s: &Value) -> u64 {
    s["watch_interval"].as_i64().unwrap_or(60).clamp(30, 3600) as u64
}

/// 只有按量计费实例关机才省钱; 包日/包周或计费方式未知都不自动关机。
fn guard_eligible(it: &Value) -> Result<(), String> {
    match it["charge"].as_str() {
        Some("payg") => Ok(()),
        Some(other) => Err(format!(
            "计费方式 {} 非按量计费，关机不省钱，跳过自动关机",
            other
        )),
        None => Err("计费方式未知，跳过自动关机".into()),
    }
}

/// 实例上次巡检没在运行(新开机/重启后)必须清空空闲计时, 否则会按旧计时立即关机。
fn prepare_watch_entry(w: &mut Value, seen_running_before: bool) {
    if !seen_running_before {
        w["idle_since"] = Value::Null;
        w["auto_shut"] = json!(false);
        w["ssh_fail"] = json!(0);
        w["last_off_attempt"] = json!(0);
        // 实例重新开机: 必须重新看到一次 GPU 任务才允许关机
        w["task_seen"] = json!(false);
        w["phase"] = json!("restarted");
    }
}

fn idle_ready(w: &Value, now: i64, idle_min: i64) -> bool {
    let since = w["idle_since"].as_i64().unwrap_or(0);
    since > 0 && now - since >= idle_min * 60
}

fn off_retry_due(w: &Value, now: i64) -> bool {
    let last = w["last_off_attempt"].as_i64().unwrap_or(0);
    last <= 0 || now - last >= 120
}

/// 守护判定(纯函数, 便于测试): 只有"已经见过 GPU 任务"且"任务完成后连续空闲满阈值"才返回 true(关机)。
/// 没跑过 GPU 任务时永远不关机; 探测失败或有 CPU 任务在跑时都不关机。
fn guard_decide(w: &mut Value, p: &ssh::Probe, now: i64, confirm_min: i64) -> bool {
    if !p.ok {
        // 探测失败期间不累计空闲: 恢复后必须重新连续空闲满阈值才关机
        w["ssh_fail"] = json!(w["ssh_fail"].as_i64().unwrap_or(0) + 1);
        w["idle_since"] = Value::Null;
        w["last_busy"] = Value::Null;
        w["phase"] = json!("probe_failed");
        return false;
    }
    w["ssh_fail"] = json!(0);
    if p.gpu_busy {
        w["task_seen"] = json!(true);
        w["last_busy"] = json!(true);
        w["idle_since"] = Value::Null;
        w["phase"] = json!("gpu_task_running");
        return false;
    }
    if p.cpu_busy {
        // 只有 CPU 侧任务: 不算"第一个 GPU 任务", 但也不关机
        w["last_busy"] = json!(true);
        w["idle_since"] = Value::Null;
        w["phase"] = json!("cpu_busy");
        return false;
    }
    w["last_busy"] = json!(false);
    if w["task_seen"] != true {
        // 还没跑过任何 GPU 任务: 绝不关机
        w["task_seen"] = json!(false);
        w["idle_since"] = Value::Null;
        w["phase"] = json!("waiting_first_gpu_task");
        return false;
    }
    if w["idle_since"].as_i64().unwrap_or(0) == 0 {
        w["idle_since"] = json!(now);
    }
    let since = w["idle_since"].as_i64().unwrap_or(now);
    let idle_s = now - since;
    w["idle_minutes_shown"] = json!((idle_s as f64 / 60.0 * 10.0).round() / 10.0);
    w["phase"] = json!("task_done_confirming");
    idle_s >= confirm_min * 60
}

/// 需要守护的实例 = (抢机成功且该任务开了守护) + (实例页手动开启守护的实例)
fn guard_targets(st: &Value) -> Vec<(i64, String)> {
    let manual = st["settings"]["manual_guards"].as_object();
    let mut out: Vec<(i64, String)> = st["grab_tasks"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter(|t| t["status"].as_str() == Some("success") && t["guard"] == true)
                .filter_map(|t| {
                    let u = t["result_uuid"].as_str().filter(|u| !u.is_empty())?;
                    if manual.and_then(|m| m.get(u)).and_then(|v| v.as_bool()) == Some(false) {
                        return None;
                    }
                    Some((t["id"].as_i64().unwrap_or(0), u.to_string()))
                })
                .collect()
        })
        .unwrap_or_default();
    if let Some(m) = manual {
        for (uuid, val) in m {
            if val.as_bool() == Some(true)
                && !uuid.is_empty()
                && !out.iter().any(|(_, u)| u == uuid)
            {
                out.push((0, uuid.clone()));
            }
        }
    }
    out
}

pub fn watchdog(ctx: Arc<Ctx>, sess: Arc<Sessions>, cfg: Arc<Config>) {
    loop {
        let (interval, confirm_min, util_thr, mem_thr): (u64, i64, f64, f64) = {
            let st = ctx.state.lock().unwrap();
            let s = &st["settings"];
            (
                effective_interval(s),
                effective_idle_minutes(s),
                s["busy_gpu_util"].as_f64().unwrap_or(10.0),
                s["busy_gpu_mem"].as_f64().unwrap_or(1000.0),
            )
        };
        let targets = guard_targets(&ctx.state.lock().unwrap());
        let mut seen: HashSet<String> = HashSet::new();
        for (tid, uuid) in &targets {
            let it = {
                let st = ctx.state.lock().unwrap();
                st["instances"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|x| x["uuid"].as_str() == Some(uuid.as_str()))
                    .cloned()
            };
            let Some(it) = it else {
                continue; // 实例还没出现在列表里
            };
            if it["status"].as_str() != Some("running") {
                continue;
            }
            seen.insert(uuid.clone());
            let alias = it["alias"].as_str().unwrap_or("").to_string();
            let short = uuid.chars().take(14).collect::<String>();
            {
                let mut st = ctx.state.lock().unwrap();
                let w = watch_obj(&mut st).entry(uuid.clone()).or_insert_with(|| {
                    json!({
                    "idle_since": Value::Null, "last_check": Value::Null,
                    "last_busy": Value::Null, "last_detail": "",
                    "ssh_fail": 0, "auto_shut": false, "task_seen": false,
                    "running_prev": false})
                });
                let seen_before = w["running_prev"] == true;
                prepare_watch_entry(w, seen_before);
            }
            // 非按量计费: 只展示原因, 不探测也不关机
            if let Err(why) = guard_eligible(&it) {
                let mut st = ctx.state.lock().unwrap();
                if let Some(w) = watch_obj(&mut st).get_mut(uuid) {
                    w["last_check"] = json!(now_hms());
                    w["last_detail"] = json!(why.clone());
                    w["skipped"] = json!(true);
                    w["phase"] = json!("skipped");
                }
                drop(st);
                continue;
            }
            let cred = pw_cred().lock().unwrap().get(uuid).cloned();
            let p = match cred {
                None => ssh::Probe::unknown("实例凭证缺失"),
                Some(c) => {
                    let host = c["proxy_host"].as_str().unwrap_or("").to_string();
                    let pass = c["root_password"].as_str().unwrap_or("").to_string();
                    match ssh_port_of(&c) {
                        None => ssh::Probe::unknown("SSH 端口字段无效"),
                        Some(port) => ssh::probe_full(&host, port, &pass, util_thr, mem_thr),
                    }
                }
            };
            let now = now_secs();
            let (off, first_task, confirm_started, fails);
            {
                let mut st = ctx.state.lock().unwrap();
                let Some(w) = watch_obj(&mut st).get_mut(uuid) else {
                    continue;
                };
                w["last_check"] = json!(now_hms());
                w["last_detail"] = json!(p.detail.clone());
                w["skipped"] = json!(false);
                let seen_before = w["task_seen"] == true;
                let idle_before = w["idle_since"].as_i64().unwrap_or(0);
                off = guard_decide(w, &p, now, confirm_min) && off_retry_due(w, now);
                if off {
                    w["last_off_attempt"] = json!(now);
                }
                first_task = p.ok && p.gpu_busy && !seen_before;
                confirm_started = w["task_seen"] == true
                    && idle_before == 0
                    && w["idle_since"].as_i64().unwrap_or(0) > 0;
                fails = w["ssh_fail"].as_i64().unwrap_or(0);
            }
            if fails == 5 {
                ctx.event(
                    "watch",
                    &format!(
                        "{}({}) 连续 {} 次 SSH 检查失败，暂不计入空闲计时，不会自动关机",
                        alias, short, fails
                    ),
                );
            }
            if first_task {
                ctx.event(
                    "watch",
                    &format!("任务#{} {}({}) 检测到 GPU 任务开始运行", tid, alias, short),
                );
            }
            if confirm_started {
                ctx.event(
                    "watch",
                    &format!(
                        "任务#{} {}({}) GPU 任务已结束，空闲确认 {} 分钟后关机",
                        tid, alias, short, confirm_min
                    ),
                );
            }
            if off {
                ctx.event(
                    "watch",
                    &format!(
                        "任务#{} {}({}) 第一个 GPU 任务已完成且空闲满 {} 分钟，自动关机",
                        tid, alias, short, confirm_min
                    ),
                );
                let d = match api::power(&sess, &cfg, uuid, false) {
                    Ok(d) => d,
                    Err(ex) => json!({"code": "NetworkError", "msg": ex}),
                };
                let code = d.get("code").and_then(|c| c.as_str()).unwrap_or("");
                let msg = d.get("msg").and_then(|m| m.as_str()).unwrap_or("");
                ctx.event(
                    "power",
                    &format!("power_off {}({}) -> {} {}", alias, short, code, msg),
                );
                let mut st = ctx.state.lock().unwrap();
                if let Some(w) = watch_obj(&mut st).get_mut(uuid) {
                    if code == "Success" {
                        w["auto_shut"] = json!(true);
                        w["idle_since"] = Value::Null;
                        w["phase"] = json!("auto_shut");
                    }
                }
                drop(st);
                ctx.save_state();
            }
        }
        {
            let mut st = ctx.state.lock().unwrap();
            let known: HashSet<String> = st["instances"]
                .as_array()
                .map(|a| {
                    a.iter()
                        .filter_map(|x| x["uuid"].as_str().map(String::from))
                        .collect()
                })
                .unwrap_or_default();
            let w = watch_obj(&mut st);
            // 实例已不存在(释放/过期)就清掉, 避免状态文件无限增长
            w.retain(|k, _| known.contains(k));
            for (k, v) in w.iter_mut() {
                v["running_prev"] = json!(seen.contains(k));
            }
            st["guard_last_sweep"] = json!(now_hms());
        }
        std::thread::sleep(Duration::from_secs(interval));
    }
}

// 供 httpd /api/rent 用: 满租自动换下一台后等实例出现
pub fn wait_instance(ctx: &Ctx, sess: &Sessions, cfg: &Config, uuid: &str) {
    ctx.event(
        "rent",
        &format!(
            "订单成功, 实例 uuid={}, 等待实例出现…",
            uuid.chars().take(20).collect::<String>()
        ),
    );
    let mut found = false;
    for _ in 0..30 {
        std::thread::sleep(Duration::from_secs(5));
        if let Ok(rows) = api::instances(sess, cfg) {
            if rows
                .iter()
                .any(|x| x.get("uuid").and_then(|u| u.as_str()) == Some(uuid))
            {
                ctx.event("rent", &format!("实例 {} 已就绪", uuid));
                found = true;
                break;
            }
        }
    }
    if !found {
        ctx.event(
            "rent",
            &format!("2 分钟内未在实例列表看到 {}, 请到控制台确认", uuid),
        );
    }
}

#[cfg(test)]
mod scan_watch_tests {
    use super::*;

    #[test]
    fn no_waiting_task_means_no_scan() {
        assert_eq!(waiting_count(&json!({"grab_tasks": []})), 0);
        assert_eq!(waiting_count(&json!({})), 0);
        assert_eq!(
            waiting_count(&json!({"grab_tasks":[
                {"id":1,"status":"success"},
                {"id":2,"status":"stopped"},
                {"id":3,"status":"waiting"}
            ]})),
            1
        );
    }

    #[test]
    fn ssh_port_accepts_number_and_string_only_when_valid() {
        assert_eq!(ssh_port_of(&json!({"ssh_port": 49563})), Some(49563));
        assert_eq!(ssh_port_of(&json!({"ssh_port": "49563"})), Some(49563));
        assert_eq!(ssh_port_of(&json!({"ssh_port": 0})), None);
        assert_eq!(ssh_port_of(&json!({"ssh_port": 70000})), None);
        assert_eq!(ssh_port_of(&json!({"ssh_port": "abc"})), None);
        assert_eq!(ssh_port_of(&json!({})), None);
    }

    #[test]
    fn idle_threshold_is_clamped_and_never_zero() {
        assert_eq!(effective_idle_minutes(&json!({"idle_minutes": 0})), 1);
        assert_eq!(effective_idle_minutes(&json!({"idle_minutes": -5})), 1);
        assert_eq!(effective_idle_minutes(&json!({"idle_minutes": 15})), 15);
        assert_eq!(effective_idle_minutes(&json!({})), 15);
        assert_eq!(effective_interval(&json!({"watch_interval": 5})), 30);
        assert_eq!(effective_interval(&json!({"watch_interval": 60})), 60);
    }

    #[test]
    fn only_payg_instances_are_auto_shutdown() {
        assert!(guard_eligible(&json!({"charge":"payg"})).is_ok());
        assert!(guard_eligible(&json!({"charge":"month"})).is_err());
        assert!(guard_eligible(&json!({})).is_err());
    }

    #[test]
    fn restart_clears_idle_timer_and_shutdown_needs_continuous_idle() {
        let mut w = json!({"idle_since": 1000, "auto_shut": true, "ssh_fail": 3,
                           "last_off_attempt": 900, "running_prev": false});
        prepare_watch_entry(&mut w, false);
        assert_eq!(w["idle_since"], Value::Null);
        assert_eq!(w["auto_shut"], false);
        assert_eq!(w["ssh_fail"], 0);
        let mut keep = json!({"idle_since": 1000, "running_prev": true});
        prepare_watch_entry(&mut keep, true);
        assert_eq!(keep["idle_since"], 1000);

        assert!(!idle_ready(&json!({"idle_since": Value::Null}), 5000, 15));
        let idle = json!({"idle_since": 1000});
        assert!(!idle_ready(&idle, 1000 + 15 * 60 - 1, 15));
        assert!(idle_ready(&idle, 1000 + 15 * 60, 15));

        let tried = json!({"last_off_attempt": 5000});
        assert!(!off_retry_due(&tried, 5100));
        assert!(off_retry_due(&tried, 5120));
        assert!(off_retry_due(&json!({"last_off_attempt": 0}), 100));
    }
}

#[cfg(test)]
mod guard_task_tests {
    use super::*;

    fn probe(ok: bool, gpu: bool, cpu: bool) -> ssh::Probe {
        ssh::Probe {
            ok,
            gpu_busy: gpu,
            cpu_busy: cpu,
            detail: String::new(),
        }
    }

    #[test]
    fn never_shuts_down_before_first_gpu_task() {
        let mut w = json!({});
        // 从没跑过 GPU 任务: 空闲再久也绝不关机
        for i in 0..10 {
            assert!(!guard_decide(
                &mut w,
                &probe(true, false, false),
                1000 + i * 600,
                2
            ));
        }
        assert_eq!(w["phase"], "waiting_first_gpu_task");
        assert_eq!(w["task_seen"], false);
        // 只有 CPU 任务也不算"第一个 GPU 任务", 同样不关机
        assert!(!guard_decide(&mut w, &probe(true, false, true), 9000, 2));
        assert_eq!(w["task_seen"], false);
        assert_eq!(w["phase"], "cpu_busy");
    }

    #[test]
    fn shuts_down_only_after_first_gpu_task_completes() {
        let mut w = json!({});
        assert!(!guard_decide(&mut w, &probe(true, true, false), 1000, 2));
        assert_eq!(w["task_seen"], true);
        assert_eq!(w["phase"], "gpu_task_running");
        // 任务结束后开始确认, 未满阈值不关机
        assert!(!guard_decide(&mut w, &probe(true, false, false), 1100, 2));
        assert_eq!(w["phase"], "task_done_confirming");
        assert!(!guard_decide(
            &mut w,
            &probe(true, false, false),
            1100 + 119,
            2
        ));
        assert!(guard_decide(
            &mut w,
            &probe(true, false, false),
            1100 + 120,
            2
        ));
    }

    #[test]
    fn new_gpu_task_or_probe_failure_restarts_confirmation() {
        let mut w = json!({"task_seen": true, "idle_since": 1000});
        // 确认期间又来了 GPU 任务: 重新计时, 不关机
        assert!(!guard_decide(&mut w, &probe(true, true, false), 5000, 2));
        assert_eq!(w["idle_since"], Value::Null);
        // 探测失败: 清空计时, 恢复后必须重新连续空闲满阈值
        assert!(!guard_decide(&mut w, &probe(false, false, false), 5100, 2));
        assert_eq!(w["idle_since"], Value::Null);
        assert_eq!(w["ssh_fail"], 1);
        assert!(!guard_decide(&mut w, &probe(true, false, false), 5200, 2));
        assert!(!guard_decide(
            &mut w,
            &probe(true, false, false),
            5200 + 119,
            2
        ));
        assert!(guard_decide(
            &mut w,
            &probe(true, false, false),
            5200 + 120,
            2
        ));
    }

    #[test]
    fn restart_requires_a_fresh_gpu_task() {
        let mut w = json!({"task_seen": true, "idle_since": 1000, "auto_shut": true,
                           "ssh_fail": 2, "last_off_attempt": 900, "running_prev": false});
        prepare_watch_entry(&mut w, false);
        assert_eq!(w["task_seen"], false);
        assert_eq!(w["idle_since"], Value::Null);
        // 重开后即使一直空闲也不关机
        assert!(!guard_decide(&mut w, &probe(true, false, false), 9999, 2));
    }

    #[test]
    fn guard_targets_only_successful_guarded_tasks() {
        let st = json!({"grab_tasks":[
            {"id":1,"status":"success","guard":true,"result_uuid":"u1"},
            {"id":2,"status":"success","guard":false,"result_uuid":"u2"},
            {"id":3,"status":"waiting","guard":true,"result_uuid":""},
            {"id":4,"status":"success","guard":true,"result_uuid":""},
            {"id":5,"status":"success","result_uuid":"u5"}
        ]});
        assert_eq!(guard_targets(&st), vec![(1, "u1".to_string())]);
        assert!(guard_targets(&json!({})).is_empty());
    }
}

#[cfg(test)]
mod order_error_tests {
    use super::*;

    fn ctx_with_task() -> (Ctx, std::path::PathBuf) {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("target")
            .join(format!(
                "order-err-{}-{}",
                std::process::id(),
                chrono::Utc::now().timestamp_micros()
            ));
        let ctx = Ctx::new(path.clone());
        ctx.state.lock().unwrap()["grab_tasks"] =
            json!([{ "id":7, "status":"waiting", "regions":["A"], "gpu_num":1 }]);
        (ctx, path)
    }

    fn cand() -> Value {
        json!({"machine_id":"m1","alias":"1机","region":"A","region_sign":"A",
               "gpu":"RTX 4090D","idle":2,"on_line":2,"max_inst":10,"binding":2})
    }

    #[test]
    fn stock_change_keeps_task_waiting_and_retries_next_round() {
        let (ctx, path) = ctx_with_task();
        let mut sent = Vec::new();
        process_snapshot(&ctx, &[cand()], |mid, _, _, _| {
            sent.push(mid.to_owned());
            Ok(
                json!({"code":"MachineGpuNumUpdateFailed","msg":"GPU库存发生变更，请刷新后重新选择"}),
            )
        });
        let st = ctx.state.lock().unwrap();
        assert_eq!(st["grab_tasks"][0]["status"], "waiting");
        assert_eq!(st["grab_tasks"][0]["needs_review"], false);
        drop(st);
        // 下一轮可以继续下单
        process_snapshot(&ctx, &[cand()], |mid, _, _, _| {
            sent.push(mid.to_owned());
            Ok(json!({"code":"Success","data":"inst-1"}))
        });
        assert_eq!(sent, ["m1", "m1"]);
        assert_eq!(
            ctx.state.lock().unwrap()["grab_tasks"][0]["status"],
            "success"
        );
        std::fs::remove_dir_all(path).unwrap();
    }

    #[test]
    fn definitive_rejection_stops_without_review_and_uncertain_keeps_review() {
        let (ctx, path) = ctx_with_task();
        process_snapshot(&ctx, &[cand()], |_, _, _, _| {
            Ok(json!({"code":"RecordNotFoundError","msg":"基础镜像不存在"}))
        });
        {
            let st = ctx.state.lock().unwrap();
            assert_eq!(st["grab_tasks"][0]["status"], "stopped");
            assert_eq!(st["grab_tasks"][0]["needs_review"], false);
        }
        let (ctx2, path2) = ctx_with_task();
        process_snapshot(&ctx2, &[cand()], |_, _, _, _| Err("超时".into()));
        {
            let st = ctx2.state.lock().unwrap();
            assert_eq!(st["grab_tasks"][0]["status"], "stopped");
            assert_eq!(st["grab_tasks"][0]["needs_review"], true);
        }
        assert!(is_transient_stock_error("MachineGpuNumUpdateFailed", ""));
        assert!(is_transient_stock_error(
            "BadRequest",
            "GPU库存发生变更，请刷新后重新选择"
        ));
        assert!(!is_transient_stock_error(
            "RecordNotFoundError",
            "基础镜像不存在"
        ));
        std::fs::remove_dir_all(path).unwrap();
        std::fs::remove_dir_all(path2).unwrap();
    }

    #[test]
    fn rent_mode_and_expand_disk_filtering_and_fresh_match_work() {
        assert!(rent_mode_allows("", 4, 1));
        assert!(!rent_mode_allows("Base2", 4, 1));
        assert!(rent_mode_allows("Base2", 4, 2));
        assert!(rent_mode_allows("Base2", 1, 1)); // 空闲不足 2 卡时放行剩余 1 卡
        assert!(!rent_mode_allows("Unit4", 8, 2));
        assert!(rent_mode_allows("Unit4", 8, 4));
        assert!(rent_mode_allows("Unit4", 8, 8));

        let task = json!({
            "gpus": ["RTX 3090", "A800-80GB"],
            "regions": ["west-B"],
            "gpu_num": 2,
            "expand_data_disk_gb": 100,
            "mount_net_disk": true,
        });
        let f = GrabFilter::from_task(&task);

        let small_disk = json!({
            "machine_id": "m_small", "region_sign": "west-B", "gpu": "RTX 3090",
            "idle": 4, "on_line": 2, "max_inst": 8, "binding": 1,
            "expand_disk_gb": 50, "mount_net_disk": true, "rent_mode": ""
        });
        assert!(!f.matches(&small_disk));

        let no_netdisk = json!({
            "machine_id": "m_nonet", "region_sign": "west-B", "gpu": "RTX 3090",
            "idle": 4, "on_line": 2, "max_inst": 8, "binding": 1,
            "expand_disk_gb": 200, "mount_net_disk": false, "rent_mode": ""
        });
        assert!(!f.matches(&no_netdisk));

        let base4_blocked = json!({
            "machine_id": "m_base4", "region_sign": "west-B", "gpu": "RTX 3090",
            "idle": 4, "on_line": 2, "max_inst": 8, "binding": 1,
            "expand_disk_gb": 200, "mount_net_disk": true, "rent_mode": "Base4"
        });
        assert!(!f.matches(&base4_blocked));

        let good = json!({
            "machine_id": "m_ok", "region_sign": "west-B", "gpu": "RTX 3090",
            "idle": 4, "on_line": 2, "max_inst": 8, "binding": 1,
            "expand_disk_gb": 200, "mount_net_disk": true, "rent_mode": "Base2"
        });
        assert!(f.matches(&good));

        // 复核阶段同样验证 max_data_disk_expand_size / mount_net_disk / rent_mode
        let raw_ok = json!({"list": [{
            "machine_id": "m_ok", "region_sign": "west-B", "gpu_name": "RTX 3090",
            "gpu_idle_num": 4, "on_line": 2, "max_instance_num": 8, "binding_instance_num": 1,
            "max_data_disk_expand_size": 200 * api::BYTES_PER_GB,
            "mount_net_disk": true, "rent_mode": "Base2"
        }]});
        assert!(fresh_match(&raw_ok, &good, &f));

        let raw_shrunk_disk = json!({"list": [{
            "machine_id": "m_ok", "region_sign": "west-B", "gpu_name": "RTX 3090",
            "gpu_idle_num": 4, "on_line": 2, "max_instance_num": 8, "binding_instance_num": 1,
            "max_data_disk_expand_size": 50 * api::BYTES_PER_GB,
            "mount_net_disk": true, "rent_mode": "Base2"
        }]});
        assert!(!fresh_match(&raw_shrunk_disk, &good, &f));
    }

    #[test]
    fn market_body_never_sends_empty_region_sign_list_and_excludes_enterprise_by_default() {
        let body = market_body_with_regions(&ManualScanOpts::default(), &[], 1, 250);
        let rlist = body["region_sign_list"].as_array().unwrap();
        assert!(!rlist.is_empty());
        assert!(rlist.iter().any(|r| r.as_str() == Some("west-B")));
        assert!(!rlist.iter().any(|r| r.as_str() == Some("west-X")));
        assert_eq!(body["page_size"], 250);

        let body_explicit = market_body_with_regions(
            &ManualScanOpts::default(),
            &["all".to_string(), "bj-B1".to_string()],
            2,
            250,
        );
        assert_eq!(body_explicit["region_sign_list"], json!(["bj-B1"]));

        let st_specific = json!({
            "grab_tasks": [
                {"id": 1, "status": "waiting", "gpus": ["RTX 3090"], "regions": ["west-B"]},
                {"id": 2, "status": "waiting", "gpus": ["RTX 4090"], "regions": ["bj-B1", "west-B"]}
            ]
        });
        assert_eq!(active_grab_regions(&st_specific), vec!["west-B", "bj-B1"]);

        let st_all = json!({
            "grab_tasks": [
                {"id": 1, "status": "waiting", "gpus": ["RTX 3090"], "regions": ["all"]}
            ]
        });
        assert!(active_grab_regions(&st_all).is_empty());
    }
}
