//! HTTP 服务(tiny_http) —— 提供完整 AutoDL 控制台本地 REST API 与扩展透传接口
use crate::api::{self, Config, CreateOrderReq, Sessions};
use crate::loops::{self, ManualScanOpts};
use crate::state::{now_md_hms, Ctx};
use serde_json::{json, Value};
use std::io::Read;
use std::sync::Arc;
use std::time::Instant;
use subtle::ConstantTimeEq;
use tiny_http::{Header, Response, Server};

const MAX_BODY: usize = 1024 * 1024;

struct HttpGuard {
    port: u16,
    session: String,
    automation: Option<String>,
}

fn header<'a>(headers: &'a [Header], name: &'static str) -> Result<Option<&'a str>, u16> {
    let mut matches = headers.iter().filter(|h| h.field.equiv(name));
    let first = matches.next().map(|h| h.value.as_str().trim());
    if matches.next().is_some() {
        return Err(400);
    }
    Ok(first)
}

impl HttpGuard {
    fn new(port: u16, automation: Option<String>) -> Self {
        let mut bytes = [0u8; 32];
        getrandom::getrandom(&mut bytes).expect("OS random generator unavailable");
        Self {
            port,
            session: bytes.iter().map(|b| format!("{b:02x}")).collect(),
            automation: automation
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty()),
        }
    }

    fn accepts(&self, token: &str) -> bool {
        let matches = |expected: &str| bool::from(expected.as_bytes().ct_eq(token.as_bytes()));
        matches(&self.session) || self.automation.as_deref().is_some_and(matches)
    }

    fn check(&self, method: &str, path: &str, headers: &[Header]) -> Result<(), u16> {
        let host = header(headers, "Host")?.unwrap_or_default();
        let origin = header(headers, "Origin")?;
        let local = ["127.0.0.1", "localhost"];
        if !local.iter().any(|h| {
            host.eq_ignore_ascii_case(h) || host.eq_ignore_ascii_case(&format!("{h}:{}", self.port))
        }) || origin.is_some_and(|o| {
            !local.iter().any(|h| {
                o.eq_ignore_ascii_case(&format!("http://{h}:{}", self.port))
                    || (self.port == 80 && o.eq_ignore_ascii_case(&format!("http://{h}")))
            })
        }) || header(headers, "Sec-Fetch-Site")?
            .is_some_and(|s| s.eq_ignore_ascii_case("cross-site"))
        {
            return Err(403);
        }
        if path.starts_with("/api/") {
            let token = header(headers, "X-Guard-Token")?;
            let bearer = header(headers, "Authorization")?
                .and_then(|v| v.split_once(' '))
                .filter(|(scheme, _)| scheme.eq_ignore_ascii_case("Bearer"))
                .map(|(_, value)| value.trim());
            if !token.is_some_and(|v| self.accepts(v)) && !bearer.is_some_and(|v| self.accepts(v)) {
                return Err(401);
            }
        }
        if method == "POST"
            && !header(headers, "Content-Type")?.is_some_and(|v| {
                v.split(';')
                    .next()
                    .unwrap_or_default()
                    .trim()
                    .eq_ignore_ascii_case("application/json")
            })
        {
            return Err(415);
        }
        Ok(())
    }

    fn html(&self) -> String {
        include_str!("../assets/index.html").replace("__GUARD_TOKEN__", &self.session)
    }
}

fn read_body(reader: impl Read) -> Result<Vec<u8>, u16> {
    let mut body = Vec::new();
    reader
        .take(MAX_BODY as u64 + 1)
        .read_to_end(&mut body)
        .map_err(|_| 400u16)?;
    if body.len() > MAX_BODY {
        return Err(413);
    }
    Ok(body)
}

pub fn serve(ctx: Arc<Ctx>, sess: Arc<Sessions>, cfg: Arc<Config>, port: u16) {
    let guard = Arc::new(HttpGuard::new(
        port,
        std::env::var("AUTODL_GUARD_API_TOKEN").ok(),
    ));
    let server = match Server::http(format!("127.0.0.1:{}", port)) {
        Ok(s) => Arc::new(s),
        Err(e) => {
            crate::winui::message_box(&format!("{port} 端口绑定失败: {}\n可能已有实例在运行。", e));
            std::process::exit(1);
        }
    };
    let mut workers = Vec::new();
    for _ in 0..8 {
        let guard = guard.clone();
        let server = server.clone();
        let ctx = ctx.clone();
        let sess = sess.clone();
        let cfg = cfg.clone();
        workers.push(std::thread::spawn(move || loop {
            let req = match server.recv() {
                Ok(r) => r,
                Err(_) => continue,
            };
            handle(&ctx, &sess, &cfg, &guard, req);
        }));
    }
    for w in workers {
        let _ = w.join();
    }
}

fn send(req: tiny_http::Request, code: u16, body: Vec<u8>, ctype: &str) {
    let mut resp = Response::from_data(body).with_status_code(code);
    if let Ok(h) = Header::from_bytes(
        &b"Content-Type"[..],
        format!("{}; charset=utf-8", ctype).as_bytes(),
    ) {
        resp = resp.with_header(h);
    }
    if let Ok(h) = Header::from_bytes(&b"Cache-Control"[..], &b"no-store, must-revalidate"[..]) {
        resp = resp.with_header(h);
    }
    resp = resp
        .with_header(Header::from_bytes("X-Content-Type-Options", "nosniff").unwrap())
        .with_header(Header::from_bytes("X-Frame-Options", "DENY").unwrap())
        .with_header(Header::from_bytes("Referrer-Policy", "no-referrer").unwrap());
    let _ = req.respond(resp);
}

fn send_json(req: tiny_http::Request, v: Value) {
    send(
        req,
        200,
        serde_json::to_vec(&v).unwrap_or_default(),
        "application/json",
    );
}

fn instance_alias(ctx: &Ctx, uuid: &str) -> String {
    let st = ctx.state.lock().unwrap();
    st["instances"]
        .as_array()
        .and_then(|a| a.iter().find(|x| x["uuid"].as_str() == Some(uuid)))
        .and_then(|x| x["alias"].as_str())
        .unwrap_or("")
        .to_string()
}

fn short_uuid(uuid: &str) -> String {
    uuid.chars().take(14).collect()
}

fn str_field(body: &Value, key: &str) -> String {
    body.get(key)
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string()
}

fn handle(
    ctx: &Arc<Ctx>,
    sess: &Arc<Sessions>,
    cfg: &Arc<Config>,
    guard: &HttpGuard,
    mut req: tiny_http::Request,
) {
    let method = req.method().to_string();
    let url = req.url().split('?').next().unwrap_or("").to_string();
    let body = match guard.check(&method, &url, req.headers()).and_then(|()| {
        if req.body_length().is_some_and(|n| n > MAX_BODY) {
            return Err(413);
        }
        read_body(req.as_reader())
    }) {
        Ok(body) => body,
        Err(status) => {
            let code = match status {
                401 => "Unauthorized",
                403 => "Forbidden",
                413 => "PayloadTooLarge",
                415 => "UnsupportedMediaType",
                _ => "BadRequest",
            };
            return send(
                req,
                status,
                json!({"code": code}).to_string().into_bytes(),
                "application/json",
            );
        }
    };
    let body: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);

    match (method.as_str(), url.as_str()) {
        ("GET", "/") | ("GET", "/index.html") => {
            // 界面 HTML 编译期嵌入, exe 自包含
            send(req, 200, guard.html().into_bytes(), "text/html");
        }
        ("GET", "/api/endpoints") => send_json(req, api_endpoints_catalog()),
        ("GET", "/api/metrics") => send_json(req, api::metrics()),
        ("GET", "/api/state") => {
            let snap = ctx.state.lock().unwrap().clone();
            send_json(req, snap);
        }
        ("GET", "/api/test_notify") => {
            ctx.event("grab", "触发测试弹窗");
            crate::api::notify(
                ctx,
                "🎉 抢到了！(测试)",
                "西北B区 · GPU 实例\n任务已自动租用并开机\n这是一条测试提醒, 点 × 才会关闭",
            );
            send(
                req,
                200,
                br#"{"code":"Success"}"#.to_vec(),
                "application/json",
            );
        }
        // ==================== 算力市场 & 租用 / 抢卡 ====================
        ("POST", "/api/scan") => api_scan(ctx, sess, cfg, req, &body),
        ("POST", "/api/rent") => api_rent(ctx, sess, cfg, req, &body),
        ("POST", "/api/grab/new") => api_grab_new(ctx, req, &body),
        ("POST", "/api/grab/guard") => {
            let id = body.get("id").map(|v| v.as_i64().unwrap_or(0)).unwrap_or(0);
            let guard = body.get("guard").and_then(|v| v.as_bool()).unwrap_or(false);
            let mut changed = false;
            {
                let mut st = ctx.state.lock().unwrap();
                let mut ruuid = String::new();
                if let Some(t) = st["grab_tasks"]
                    .as_array_mut()
                    .unwrap()
                    .iter_mut()
                    .find(|x| x["id"].as_i64() == Some(id))
                {
                    t["guard"] = json!(guard);
                    ruuid = t["result_uuid"].as_str().unwrap_or("").to_string();
                    changed = true;
                }
                if !ruuid.is_empty() && st["settings"]["manual_guards"].is_object() {
                    st["settings"]["manual_guards"]
                        .as_object_mut()
                        .unwrap()
                        .remove(&ruuid);
                }
            }
            if changed {
                ctx.event(
                    "guard",
                    &format!(
                        "任务#{} 关机守护{}",
                        id,
                        if guard { "开启" } else { "关闭" }
                    ),
                );
                ctx.save_state();
            }
            send_json(req, json!({"code": "Success"}));
        }
        ("POST", "/api/grab/resume") => {
            let id = body.get("id").map(|v| v.as_i64().unwrap_or(0)).unwrap_or(0);
            let mut review_blocked = false;
            let mut resumed = false;
            {
                let mut st = ctx.state.lock().unwrap();
                if let Some(t) = st["grab_tasks"]
                    .as_array_mut()
                    .unwrap()
                    .iter_mut()
                    .find(|x| x["id"].as_i64() == Some(id))
                {
                    if t["needs_review"] == true {
                        review_blocked = true;
                    } else if t["status"].as_str() == Some("stopped") {
                        t["status"] = json!("waiting");
                        t["last_msg"] = json!("已重新挂上, 等待匹配空闲卡…");
                        resumed = true;
                    }
                }
            }
            if review_blocked {
                send_json(
                    req,
                    json!({"code": "Conflict", "msg": "该任务存在结果未明订单，为防重复扣费请先核对实例列表后删除重建"}),
                );
                return;
            }
            if resumed {
                ctx.event("grab", &format!("任务#{} 重新挂起继续抢卡", id));
                ctx.save_state();
                loops::wake_market();
            }
            send_json(req, json!({"code": "Success"}));
        }
        ("POST", "/api/grab/clear_stopped") => {
            let cleared = {
                let mut st = ctx.state.lock().unwrap();
                let arr = st["grab_tasks"].as_array_mut().unwrap();
                let before = arr.len();
                arr.retain(|x| {
                    !(x["status"].as_str() == Some("stopped") && x["needs_review"] != true)
                });
                before.saturating_sub(arr.len())
            };
            if cleared > 0 {
                ctx.save_state();
            }
            send_json(req, json!({"code": "Success", "cleared": cleared}));
        }
        ("POST", "/api/grab/stop") => {
            let id = body.get("id").map(|v| v.as_i64().unwrap_or(0)).unwrap_or(0);
            {
                let mut st = ctx.state.lock().unwrap();
                if let Some(t) = st["grab_tasks"]
                    .as_array_mut()
                    .unwrap()
                    .iter_mut()
                    .find(|x| x["id"].as_i64() == Some(id))
                {
                    if t["status"].as_str() == Some("waiting") {
                        t["status"] = json!("stopped");
                        t["last_msg"] = json!("手动停止");
                    }
                }
            }
            ctx.event("grab", &format!("任务#{} 手动停止", id));
            ctx.save_state();
            send_json(req, json!({"code": "Success"}));
        }
        ("POST", "/api/grab/del") => {
            let id = body.get("id").map(|v| v.as_i64().unwrap_or(0)).unwrap_or(0);
            {
                let mut st = ctx.state.lock().unwrap();
                let arr = st["grab_tasks"].as_array_mut().unwrap();
                arr.retain(|x| x["id"].as_i64() != Some(id));
            }
            ctx.save_state();
            send_json(req, json!({"code": "Success"}));
        }

        // ==================== 容器实例电源与生命周期 ====================
        ("POST", "/api/power") => api_power(ctx, sess, cfg, req, &body, None),
        ("POST", "/api/instance/power_non_gpu") => {
            api_power(ctx, sess, cfg, req, &body, Some("non_gpu"))
        }
        ("POST", "/api/instance/restart") => api_instance_restart(ctx, sess, cfg, req, &body),
        ("POST", "/api/instance/recreate") => api_instance_recreate(ctx, sess, cfg, req, &body),
        ("POST", "/api/release") => {
            let uuid = str_field(&body, "uuid");
            if uuid.is_empty() {
                send_json(req, json!({"code": "BadRequest", "msg": "缺少 uuid"}));
                return;
            }
            let alias = instance_alias(ctx, &uuid);
            let d = api::release(sess, cfg, &uuid)
                .unwrap_or_else(|e| json!({"code": "NetworkError", "error": e, "msg": e}));
            let code = d.get("code").and_then(|c| c.as_str()).unwrap_or("");
            let msg = d.get("msg").and_then(|m| m.as_str()).unwrap_or("");
            ctx.event(
                "power",
                &format!(
                    "release {}({}) -> {} {}",
                    alias,
                    short_uuid(&uuid),
                    code,
                    msg
                ),
            );
            loops::wake_refresher();
            send_json(req, d);
        }
        ("POST", "/api/instance/refresh") => {
            loops::wake_refresher();
            let _ = loops::wallet_once(ctx, sess, cfg);
            send_json(req, json!({"code": "Success"}));
        }
        ("POST", "/api/instance/guard") => {
            let uuid = str_field(&body, "uuid");
            let guard = body.get("guard").and_then(|v| v.as_bool()).unwrap_or(false);
            if !uuid.is_empty() {
                let alias = {
                    let mut st = ctx.state.lock().unwrap();
                    if !st["settings"]["manual_guards"].is_object() {
                        st["settings"]["manual_guards"] = json!({});
                    }
                    st["settings"]["manual_guards"][&uuid] = json!(guard);
                    if let Some(tasks) = st["grab_tasks"].as_array_mut() {
                        for t in tasks.iter_mut() {
                            if t["result_uuid"].as_str() == Some(uuid.as_str()) {
                                t["guard"] = json!(guard);
                            }
                        }
                    }
                    st["instances"]
                        .as_array()
                        .and_then(|a| a.iter().find(|x| x["uuid"].as_str() == Some(uuid.as_str())))
                        .and_then(|x| x["alias"].as_str())
                        .unwrap_or("")
                        .to_string()
                };
                ctx.event(
                    "guard",
                    &format!(
                        "实例 {}({}) 关机守护{}",
                        alias,
                        short_uuid(&uuid),
                        if guard { "开启" } else { "关闭" }
                    ),
                );
                ctx.save_state();
            }
            send_json(req, json!({"code": "Success"}));
        }

        // ==================== 容器实例高级配置 / 磁盘 / 镜像 / 克隆 ====================
        ("POST", "/api/instance/rename") => api_instance_rename(ctx, sess, cfg, req, &body),
        ("POST", "/api/instance/timed_shutdown") => {
            api_instance_timed_shutdown(ctx, sess, cfg, req, &body)
        }
        ("POST", "/api/instance/detail") => api_instance_detail(sess, cfg, req, &body),
        ("POST", "/api/instance/monitor") => api_instance_monitor(sess, cfg, req, &body),
        ("POST", "/api/instance/disk_preview") => {
            api_instance_disk(ctx, sess, cfg, req, &body, true)
        }
        ("POST", "/api/instance/disk_change") => {
            api_instance_disk(ctx, sess, cfg, req, &body, false)
        }
        ("POST", "/api/instance/change_config") => {
            api_instance_change_config(ctx, sess, cfg, req, &body)
        }
        ("POST", "/api/instance/reset") => api_instance_reset(ctx, sess, cfg, req, &body),
        ("POST", "/api/instance/change_image") => {
            api_instance_change_image(ctx, sess, cfg, req, &body)
        }
        ("POST", "/api/instance/save_image") => api_instance_save_image(ctx, sess, cfg, req, &body),
        ("POST", "/api/instance/clone") => api_instance_clone(ctx, sess, cfg, req, &body),
        ("POST", "/api/instance/protocol") => api_instance_protocol(ctx, sess, cfg, req, &body),

        // ==================== SSH 实例管理 & 内置终端 ====================
        ("POST", "/api/instance/web_urls") => {
            let uuid = str_field(&body, "uuid");
            let result = instance_web_urls(&uuid);
            send_json(req, result);
        }
        ("POST", "/api/instance/ssh_cred") => api_instance_ssh_cred(req, &body),
        ("POST", "/api/instance/ssh_terminal") => api_instance_ssh_terminal(ctx, req, &body),
        ("POST", "/api/instance/ssh_exec") => api_instance_ssh_exec(ctx, req, &body),
        ("POST", "/api/instance/ssh_pwd") => api_instance_ssh_pwd(ctx, sess, cfg, req, &body),

        // ==================== 镜像管理(基础 / 私有 / 社区) ====================
        ("POST", "/api/images/refresh") => {
            loops::images_once(ctx, sess, cfg);
            let st = ctx.state.lock().unwrap();
            send_json(
                req,
                json!({
                    "code": "Success",
                    "base_count": st["images"].as_array().map(|a| a.len()).unwrap_or(0),
                    "private_count": st["private_images"].as_array().map(|a| a.len()).unwrap_or(0),
                    "cg_count": st["cg_images"].as_array().map(|a| a.len()).unwrap_or(0),
                }),
            );
        }
        ("POST", "/api/image/private/list") => match loops::private_images_once(ctx, sess, cfg) {
            Ok(v) => send_json(req, v),
            Err(e) => send_json(req, json!({"code": "NetworkError", "msg": e})),
        },
        ("POST", "/api/image/private/rename") => {
            api_private_image_rename(ctx, sess, cfg, req, &body)
        }
        ("POST", "/api/image/private/delete") => {
            api_private_image_delete(ctx, sess, cfg, req, &body)
        }
        ("POST", "/api/image/cg/search") => {
            let q = str_field(&body, "query");
            match loops::cg_images_search(ctx, sess, cfg, &q) {
                Ok(v) => send_json(req, v),
                Err(e) => send_json(req, json!({"code": "NetworkError", "msg": e})),
            }
        }

        // ==================== 守护配置 / 子账号登录 / 通用开放透传 ====================
        ("POST", "/api/settings") => api_settings(ctx, req, &body),
        ("POST", "/api/login") => api_login(ctx, sess, cfg, req, &body),
        ("POST", "/api/autodl/call") => api_autodl_passthrough(sess, cfg, req, &body),

        _ => send(
            req,
            404,
            br#"{"code":"NotFound","error":"not found"}"#.to_vec(),
            "application/json",
        ),
    }
}

fn api_settings(ctx: &Arc<Ctx>, req: tiny_http::Request, body: &Value) {
    {
        let mut st = ctx.state.lock().unwrap();
        if let (Some(sobj), Some(bobj)) = (st["settings"].as_object_mut(), body.as_object()) {
            for k in [
                "guard_enabled",
                "specs",
                "custom_gpus",
                "idle_minutes",
                "watch_interval",
                "busy_gpu_util",
                "busy_gpu_mem",
            ] {
                if let Some(v) = bobj.get(k) {
                    sobj.insert(k.into(), v.clone());
                }
            }
            if bobj.get("specs").is_some() {
                sobj.insert("specs_user_set".into(), json!(true));
            }
        }
        if let Some(cg) = body.get("custom_gpus").and_then(|v| v.as_array()) {
            let names: Vec<String> = cg
                .iter()
                .filter_map(|v| v.as_str().map(|s| s.trim().to_string()))
                .filter(|s| !s.is_empty())
                .collect();
            if let Some(cat) = st["gpu_catalog"].as_array_mut() {
                for g in names {
                    if !cat.iter().any(|x| x["name"].as_str() == Some(g.as_str())) {
                        cat.push(
                            json!({"name": g, "group": "other", "vram_gb": 0, "ref_price": 0.0}),
                        );
                    }
                }
            }
        }
    }
    if body.get("guard_enabled").is_some() {
        let to = body["guard_enabled"].as_bool().unwrap_or(false);
        ctx.event(
            "guard",
            if to {
                "关机守护 开启(监测子账号全部运行实例)"
            } else {
                "关机守护 关闭"
            },
        );
    } else {
        ctx.event("guard", "守护与筛选参数已更新");
    }
    ctx.save_state();
    send_json(req, json!({"code": "Success"}));
}

fn api_scan(
    ctx: &Arc<Ctx>,
    sess: &Arc<Sessions>,
    cfg: &Arc<Config>,
    req: tiny_http::Request,
    body: &Value,
) {
    let specs: Vec<String> = body
        .get("specs")
        .and_then(|v| v.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|x| x.as_str().map(|s| s.trim().to_string()))
                .filter(|s| !s.is_empty() && s != "all")
                .collect()
        })
        .unwrap_or_default();
    let regions: Vec<String> = body
        .get("regions")
        .and_then(|v| v.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|x| x.as_str().map(|s| s.trim().to_string()))
                .filter(|s| !s.is_empty() && s != "all")
                .collect()
        })
        .unwrap_or_default();
    let charge_type = body
        .get("charge_type")
        .and_then(|v| v.as_str())
        .filter(|&s| matches!(s, "payg" | "daily" | "weekly" | "monthly"))
        .unwrap_or("payg")
        .to_string();
    let min_idle_gpu = body
        .get("min_idle_gpu")
        .and_then(|v| v.as_i64())
        .unwrap_or(1)
        .max(0);
    let mount_net_disk = body
        .get("mount_net_disk")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let opts = ManualScanOpts {
        specs,
        regions,
        charge_type,
        min_idle_gpu,
        mount_net_disk,
    };
    let started = loops::trigger_manual_scan_opts(ctx.clone(), sess.clone(), cfg.clone(), opts);
    send_json(req, json!({"code": "Success", "started": started}));
}

fn api_power(
    ctx: &Arc<Ctx>,
    sess: &Arc<Sessions>,
    cfg: &Arc<Config>,
    req: tiny_http::Request,
    body: &Value,
    override_mode: Option<&str>,
) {
    let uuid = str_field(body, "uuid");
    if uuid.is_empty() {
        send_json(req, json!({"code": "BadRequest", "msg": "缺少 uuid"}));
        return;
    }
    let mode = override_mode.or_else(|| body.get("mode").and_then(|v| v.as_str()));
    let on = if override_mode == Some("non_gpu") {
        true
    } else {
        body.get("on").and_then(|v| v.as_bool()).unwrap_or(false)
    };
    let d = api::power_mode(sess, cfg, &uuid, on, mode)
        .unwrap_or_else(|e| json!({"code": "NetworkError", "error": e, "msg": e}));
    let alias = instance_alias(ctx, &uuid);
    let code = d.get("code").and_then(|c| c.as_str()).unwrap_or("");
    let msg = d.get("msg").and_then(|m| m.as_str()).unwrap_or("");
    let action_lbl = if on && mode == Some("non_gpu") {
        "power_on(non_gpu)"
    } else if on {
        "power_on"
    } else {
        "power_off"
    };
    ctx.event(
        "power",
        &format!(
            "{} {} {} -> {} {}",
            alias,
            action_lbl,
            short_uuid(&uuid),
            code,
            msg
        ),
    );
    loops::wake_refresher();
    send_json(req, d);
}

fn api_rent(
    ctx: &Arc<Ctx>,
    sess: &Arc<Sessions>,
    cfg: &Arc<Config>,
    req: tiny_http::Request,
    body: &Value,
) {
    let machine_id = str_field(body, "machine_id");
    if machine_id.is_empty() {
        send_json(req, json!({"code": "BadRequest", "msg": "未选择机器"}));
        return;
    }
    let charge_type = body
        .get("charge_type")
        .and_then(|v| v.as_str())
        .filter(|&s| matches!(s, "payg" | "daily" | "weekly" | "monthly"))
        .unwrap_or("payg");
    let gpu_num = body
        .get("gpu_num")
        .and_then(|v| v.as_i64())
        .unwrap_or(1)
        .max(1);
    let expand_gb = body
        .get("expand_data_disk_gb")
        .and_then(|v| v.as_i64())
        .unwrap_or(0)
        .max(0);
    let base_img = str_field(body, "base_image_uuid");
    let priv_img = str_field(body, "private_image_uuid");
    let rep_uuid = str_field(body, "reproduction_uuid");
    let rep_id = body
        .get("reproduction_id")
        .and_then(|v| v.as_i64())
        .unwrap_or(0);
    let cg_app_uuid = str_field(body, "cg_application_uuid");
    let cg_app_info = body.get("cg_application_info").cloned().unwrap_or_else(
        || json!({"image_name": "", "current_version_id": 0, "current_version": "", "image_id": 0}),
    );
    if base_img.is_empty() && priv_img.is_empty() && rep_uuid.is_empty() && cg_app_uuid.is_empty() {
        send_json(
            req,
            json!({"code": "BadRequest", "msg": "请选择基础镜像、私有镜像或社区镜像"}),
        );
        return;
    }

    if charge_type == "payg" {
        let gpu = body
            .get("gpu")
            .and_then(|v| v.as_str())
            .filter(|s| !s.trim().is_empty())
            .unwrap_or("all")
            .to_string();
        let guard = body.get("guard").and_then(|v| v.as_bool()).unwrap_or(true);
        api_grab_new(
            ctx,
            req,
            &json!({
                "machine_id": machine_id,
                "gpus": [gpu],
                "gpu_num": gpu_num,
                "expand_data_disk_gb": expand_gb,
                "image_type": body.get("image_type").and_then(|v| v.as_str()).unwrap_or("base"),
                "image_label": body.get("image_label").and_then(|v| v.as_str()).unwrap_or(""),
                "base_image_uuid": base_img,
                "private_image_uuid": priv_img,
                "reproduction_uuid": rep_uuid,
                "reproduction_id": rep_id,
                "cg_application_uuid": cg_app_uuid,
                "cg_application_info": cg_app_info,
                "instance_name": str_field(body, "instance_name"),
                "guard": guard,
            }),
        );
        return;
    }

    // 包日 / 包周 / 包月: 直接单次创建预付费订单(可选自动余额支付)
    let duration = body
        .get("duration")
        .and_then(|v| v.as_i64())
        .unwrap_or(1)
        .max(1);
    let auto_pay = body
        .get("auto_pay")
        .and_then(|v| v.as_bool())
        .unwrap_or(true);
    let effective_base = if !priv_img.is_empty() || !rep_uuid.is_empty() || !cg_app_uuid.is_empty()
    {
        String::new()
    } else {
        base_img
    };
    let order_req = CreateOrderReq {
        machine_id,
        charge_type: charge_type.to_string(),
        gpu_num,
        duration,
        expand_data_disk_gb: expand_gb,
        instance_name: str_field(body, "instance_name"),
        base_image_uuid: effective_base,
        private_image_uuid: priv_img,
        reproduction_uuid: rep_uuid,
        reproduction_id: rep_id,
        cg_application_uuid: cg_app_uuid,
        cg_application_info: cg_app_info,
        auto_pay,
    };
    match api::create_order_once(ctx, sess, cfg, &order_req) {
        Ok(d) => {
            loops::wake_refresher();
            let _ = loops::wallet_once(ctx, sess, cfg);
            send_json(req, d);
        }
        Err(e) => {
            loops::wake_refresher();
            send_json(
                req,
                json!({
                    "code": "OrderUncertain",
                    "msg": format!("请求异常或超时({})，为防重复扣费未自动重试，请前往实例列表核对", e)
                }),
            );
        }
    }
}

pub(crate) fn parse_new_task_gpus(
    body: &Value,
    has_machine: bool,
) -> Result<Vec<String>, &'static str> {
    let mut gpus: Vec<String> = Vec::new();
    if let Some(arr) = body.get("gpus").and_then(|v| v.as_array()) {
        for item in arr {
            if let Some(s) = item.as_str().map(|s| s.trim()).filter(|s| !s.is_empty()) {
                if s == "all" {
                    gpus = vec!["all".into()];
                    break;
                }
                if s != "any" && !gpus.iter().any(|x| x == s) {
                    gpus.push(s.to_string());
                }
            }
        }
    }
    if gpus.is_empty() {
        if let Some(single) = body
            .get("gpu")
            .and_then(|v| v.as_str())
            .map(|s| s.trim())
            .filter(|s| !s.is_empty() && *s != "any")
        {
            if single == "all" {
                gpus = vec!["all".into()];
            } else {
                gpus = vec![single.to_string()];
            }
        } else if has_machine {
            gpus = vec!["all".into()];
        }
    }
    if gpus.is_empty() {
        Err("请至少选择一种 GPU 卡型（或明确选择“不限卡型”）")
    } else {
        Ok(gpus)
    }
}

fn api_grab_new(ctx: &Arc<Ctx>, req: tiny_http::Request, body: &Value) {
    let mut id = (std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0)
        / 100) as i64
        % 100000000;
    let regions = body
        .get("regions")
        .and_then(|r| r.as_array())
        .cloned()
        .filter(|a| !a.is_empty())
        .unwrap_or_else(|| vec![json!("all")]);
    let has_machine = body
        .get("machine_id")
        .and_then(|v| v.as_str())
        .is_some_and(|s| !s.trim().is_empty());

    // 严禁默认回退到 RTX 4090 / 4090D: 未选卡型且非指定单机时直接提示用户选择
    let gpus = match parse_new_task_gpus(body, has_machine) {
        Ok(g) => g,
        Err(msg) => {
            send_json(req, json!({"code": "BadRequest", "msg": msg}));
            return;
        }
    };

    let base_img = str_field(body, "base_image_uuid");
    let priv_img = str_field(body, "private_image_uuid");
    let rep_uuid = str_field(body, "reproduction_uuid");
    let rep_id = body
        .get("reproduction_id")
        .and_then(|v| v.as_i64())
        .unwrap_or(0);
    let cg_app_uuid = str_field(body, "cg_application_uuid");
    let cg_app_info = body.get("cg_application_info").cloned().unwrap_or_else(
        || json!({"image_name": "", "current_version_id": 0, "current_version": "", "image_id": 0}),
    );
    if base_img.is_empty() && priv_img.is_empty() && rep_uuid.is_empty() && cg_app_uuid.is_empty() {
        send_json(
            req,
            json!({"code": "BadRequest", "msg": "请选择基础镜像、私有镜像或社区镜像"}),
        );
        return;
    }

    let gpu_summary = if gpus.first().map(|s| s.as_str()) == Some("all") {
        "all".to_string()
    } else if gpus.len() == 1 {
        gpus[0].clone()
    } else {
        gpus.join(" / ")
    };

    let prefer_order = body
        .get("prefer_order")
        .and_then(|v| v.as_str())
        .filter(|&s| s == "price" || s == "gpu_order")
        .unwrap_or("gpu_order");
    let max_price = body
        .get("max_price")
        .and_then(|v| v.as_f64())
        .filter(|&p| p > 0.0);
    let gpu_num = body
        .get("gpu_num")
        .and_then(|v| v.as_i64())
        .unwrap_or(1)
        .max(1);
    let expand_gb = body
        .get("expand_data_disk_gb")
        .and_then(|v| v.as_i64())
        .unwrap_or(0)
        .max(0);
    let mount_net_disk = body
        .get("mount_net_disk")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let image_type = body
        .get("image_type")
        .and_then(|v| v.as_str())
        .filter(|&s| matches!(s, "base" | "private" | "cg"))
        .unwrap_or(if !priv_img.is_empty() {
            "private"
        } else if !rep_uuid.is_empty() {
            "cg"
        } else {
            "base"
        });
    let image_label = str_field(body, "image_label");
    let name = str_field(body, "instance_name");
    let effective_base = if !priv_img.is_empty() || !rep_uuid.is_empty() || !cg_app_uuid.is_empty()
    {
        String::new()
    } else {
        base_img
    };

    let t = json!({
        "id": id,
        "created": now_md_hms(),
        "machine_id": body.get("machine_id"),
        "acceptance_shutdown": body["acceptance_shutdown"].as_bool().unwrap_or(false),
        "guard": body.get("guard").and_then(|v| v.as_bool()).unwrap_or(true),
        "regions": regions,
        "gpus": gpus,
        "gpu": gpu_summary,
        "prefer_order": prefer_order,
        "max_price": max_price,
        "gpu_num": gpu_num,
        "expand_data_disk_gb": expand_gb,
        "mount_net_disk": mount_net_disk,
        "image_type": image_type,
        "image_label": image_label,
        "base_image_uuid": effective_base,
        "private_image_uuid": priv_img,
        "reproduction_uuid": rep_uuid,
        "reproduction_id": rep_id,
        "cg_application_uuid": cg_app_uuid,
        "cg_application_info": cg_app_info,
        "instance_name": name,
        "status": "waiting",
        "tries": 0, "last_try": "", "last_msg": "已挂上, 等待匹配空闲卡…",
        "result_uuid": "", "result_alias": "",
    });
    let region_txt = if regions.first().and_then(|r| r.as_str()) == Some("all") {
        "全部地区".to_string()
    } else {
        regions
            .iter()
            .filter_map(|r| r.as_str())
            .collect::<Vec<_>>()
            .join(",")
    };
    let gpu_txt = if gpu_summary == "all" {
        "不限卡型".to_string()
    } else {
        gpu_summary.clone()
    };
    let disk_txt = if expand_gb > 0 {
        format!(" +扩容盘{}GB", expand_gb)
    } else {
        String::new()
    };
    {
        let mut st = ctx.state.lock().unwrap();
        if t["acceptance_shutdown"] == true
            && (name.is_empty()
                || st["api_ok"] != true
                || st["instances"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|i| i["name"] == name.as_str())
                || st["grab_tasks"].as_array().unwrap().iter().any(|old| {
                    old["instance_name"] == name.as_str()
                        || old["status"] == "waiting"
                        || old["needs_review"] == true
                }))
        {
            drop(st);
            send_json(
                req,
                json!({"code":"Conflict","msg":"实例未核对或已有同名、等待、待核账任务"}),
            );
            return;
        }
        let tasks = st["grab_tasks"].as_array_mut().unwrap();
        while tasks.iter().any(|x| x["id"].as_i64() == Some(id)) {
            id += 1;
        }
        let mut t = t;
        t["id"] = json!(id);
        tasks.insert(0, t);
    }
    ctx.event(
        "grab",
        &format!(
            "新建抢机任务#{}: {} {} x{}{}, 后台监测中",
            id, region_txt, gpu_txt, gpu_num, disk_txt
        ),
    );
    ctx.save_state();
    loops::wake_market();
    send_json(req, json!({"code": "Success", "data": id}));
}

// ==================== 容器实例运维操作实现 ====================

fn api_instance_restart(
    ctx: &Arc<Ctx>,
    sess: &Arc<Sessions>,
    cfg: &Arc<Config>,
    req: tiny_http::Request,
    body: &Value,
) {
    let uuid = str_field(body, "uuid");
    if uuid.is_empty() {
        send_json(req, json!({"code": "BadRequest", "msg": "缺少 uuid"}));
        return;
    }
    let alias = instance_alias(ctx, &uuid);
    let d = sess
        .sub_api(
            cfg,
            "/api/v1/instance/restart",
            Some(&json!({"instance_uuid": uuid})),
        )
        .unwrap_or_else(|e| json!({"code": "NetworkError", "msg": e}));
    ctx.event(
        "power",
        &format!(
            "{} restart {} -> {} {}",
            alias,
            short_uuid(&uuid),
            d["code"].as_str().unwrap_or(""),
            d["msg"].as_str().unwrap_or("")
        ),
    );
    loops::wake_refresher();
    send_json(req, d);
}

fn api_instance_recreate(
    ctx: &Arc<Ctx>,
    sess: &Arc<Sessions>,
    cfg: &Arc<Config>,
    req: tiny_http::Request,
    body: &Value,
) {
    let uuid = str_field(body, "uuid");
    if uuid.is_empty() {
        send_json(req, json!({"code": "BadRequest", "msg": "缺少 uuid"}));
        return;
    }
    let alias = instance_alias(ctx, &uuid);
    let d = sess
        .sub_api(
            cfg,
            "/api/v1/instance/recreate",
            Some(&json!({"instance_uuid": uuid})),
        )
        .unwrap_or_else(|e| json!({"code": "NetworkError", "msg": e}));
    if d["code"] == "Success" {
        forget_instance_key(&uuid);
    }
    ctx.event(
        "power",
        &format!(
            "{} recreate {} -> {} {}",
            alias,
            short_uuid(&uuid),
            d["code"].as_str().unwrap_or(""),
            d["msg"].as_str().unwrap_or("")
        ),
    );
    loops::wake_refresher();
    send_json(req, d);
}

fn api_instance_rename(
    ctx: &Arc<Ctx>,
    sess: &Arc<Sessions>,
    cfg: &Arc<Config>,
    req: tiny_http::Request,
    body: &Value,
) {
    let uuid = str_field(body, "uuid");
    let name = body
        .get("name")
        .or_else(|| body.get("instance_name"))
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    if uuid.is_empty() {
        send_json(req, json!({"code": "BadRequest", "msg": "缺少 uuid"}));
        return;
    }
    let d = sess
        .sub_api_method(
            cfg,
            "PUT",
            "/api/v1/instance/name",
            Some(&json!({"instance_uuid": uuid, "instance_name": name})),
        )
        .unwrap_or_else(|e| json!({"code": "NetworkError", "msg": e}));
    if d["code"].as_str() == Some("Success") {
        let mut st = ctx.state.lock().unwrap();
        if let Some(arr) = st["instances"].as_array_mut() {
            if let Some(inst) = arr
                .iter_mut()
                .find(|x| x["uuid"].as_str() == Some(uuid.as_str()))
            {
                inst["name"] = json!(name);
            }
        }
    }
    ctx.event(
        "info",
        &format!(
            "修改实例 {} 备注名 -> \"{}\" ({})",
            short_uuid(&uuid),
            name,
            d["code"].as_str().unwrap_or("")
        ),
    );
    loops::wake_refresher();
    send_json(req, d);
}

fn api_instance_timed_shutdown(
    ctx: &Arc<Ctx>,
    sess: &Arc<Sessions>,
    cfg: &Arc<Config>,
    req: tiny_http::Request,
    body: &Value,
) {
    let uuid = str_field(body, "uuid");
    if uuid.is_empty() {
        send_json(req, json!({"code": "BadRequest", "msg": "缺少 uuid"}));
        return;
    }
    let raw = str_field(body, "shutdown_at");
    let normalized = if raw.is_empty() {
        Value::Null
    } else {
        let s = raw.replace('T', " ");
        let trimmed = if s.len() >= 16 { &s[..16] } else { s.as_str() };
        json!(trimmed)
    };
    let d = sess
        .sub_api(
            cfg,
            "/api/v1/instance/timed/shutdown",
            Some(&json!({"instance_uuid": uuid, "shutdown_at": normalized})),
        )
        .unwrap_or_else(|e| json!({"code": "NetworkError", "msg": e}));
    ctx.event(
        "power",
        &format!(
            "定时关机 {} -> {:?} ({})",
            short_uuid(&uuid),
            normalized,
            d["code"].as_str().unwrap_or("")
        ),
    );
    loops::wake_refresher();
    send_json(req, d);
}

fn valid_uuid_param(uuid: &str) -> bool {
    !uuid.is_empty()
        && uuid
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

fn api_instance_detail(
    sess: &Arc<Sessions>,
    cfg: &Arc<Config>,
    req: tiny_http::Request,
    body: &Value,
) {
    let uuid = str_field(body, "uuid");
    if !valid_uuid_param(&uuid) {
        send_json(req, json!({"code": "BadRequest", "msg": "无效的 uuid"}));
        return;
    }
    let snap = sess
        .sub_api(
            cfg,
            &format!("/api/v1/instance/snapshot?instance_uuid={}", uuid),
            None,
        )
        .unwrap_or_else(|e| json!({"code": "NetworkError", "msg": e}));
    let det = sess
        .sub_api(
            cfg,
            &format!("/api/v1/instance/detail?instance_uuid={}", uuid),
            None,
        )
        .unwrap_or_else(|_| json!({}));
    if snap["code"].as_str() != Some("Success") {
        send_json(req, snap);
        return;
    }
    send_json(
        req,
        json!({
            "code": "Success",
            "data": {
                "snapshot": snap["data"],
                "detail": det["data"],
            }
        }),
    );
}

fn api_instance_monitor(
    sess: &Arc<Sessions>,
    cfg: &Arc<Config>,
    req: tiny_http::Request,
    body: &Value,
) {
    let uuid = str_field(body, "uuid");
    if !valid_uuid_param(&uuid) {
        send_json(req, json!({"code": "BadRequest", "msg": "无效的 uuid"}));
        return;
    }
    let d = sess
        .sub_api(
            cfg,
            &format!("/api/v1/instance/monitor?instance_uuid={}", uuid),
            None,
        )
        .unwrap_or_else(|e| json!({"code": "NetworkError", "msg": e}));
    send_json(req, d);
}

fn api_instance_disk(
    ctx: &Arc<Ctx>,
    sess: &Arc<Sessions>,
    cfg: &Arc<Config>,
    req: tiny_http::Request,
    body: &Value,
    is_preview: bool,
) {
    let uuid = str_field(body, "uuid");
    if !valid_uuid_param(&uuid) {
        send_json(req, json!({"code": "BadRequest", "msg": "无效的 uuid"}));
        return;
    }
    let opt_raw = str_field(body, "opt_type");
    let is_shrink = matches!(opt_raw.as_str(), "shrink" | "data_disk_shrink");
    let opt_type = if is_shrink {
        "data_disk_shrink"
    } else {
        "data_disk_expand"
    };
    let change_gb = body
        .get("change_gb")
        .and_then(|v| v.as_i64())
        .unwrap_or(0)
        .max(0);
    if !is_preview && change_gb < 1 {
        send_json(
            req,
            json!({"code": "BadRequest", "msg": "变更容量必须大于等于 1 GB"}),
        );
        return;
    }

    // 拉取实时快照以精确获取当前 expand_data_disk_size 与 machine_id
    let snap = match sess.sub_api(
        cfg,
        &format!("/api/v1/instance/snapshot?instance_uuid={}", uuid),
        None,
    ) {
        Ok(s) if s["code"].as_str() == Some("Success") => s,
        Ok(s) => {
            send_json(req, s);
            return;
        }
        Err(e) => {
            send_json(req, json!({"code": "NetworkError", "msg": e}));
            return;
        }
    };
    let cur_expand_bytes = snap["data"]["expand_data_disk_size"]
        .as_i64()
        .or_else(|| snap["data"]["data_disk_expand_size"].as_i64())
        .unwrap_or(0)
        .max(0);
    let machine_id = snap["data"]["machine_id"]
        .as_str()
        .or_else(|| snap["data"]["machine"]["machine_id"].as_str())
        .unwrap_or("")
        .to_string();
    let charge_type = snap["data"]["charge_type"].as_str().unwrap_or("payg");
    let delta_bytes = api::gb_to_bytes(change_gb);

    if is_preview {
        let (p_change, p_expand) = if !is_shrink {
            if cur_expand_bytes == 0 && delta_bytes == 0 && charge_type != "payg" {
                (api::BYTES_PER_GB, api::BYTES_PER_GB)
            } else {
                (delta_bytes, cur_expand_bytes.saturating_add(delta_bytes))
            }
        } else {
            (delta_bytes, (cur_expand_bytes - delta_bytes).max(0))
        };
        let payload = json!({
            "change_size": p_change,
            "data_disk_expand_size": p_expand,
            "instance_uuid": uuid,
            "machine_id": machine_id,
            "opt_type": opt_type,
        });
        let mut d = sess
            .sub_api(
                cfg,
                "/api/v1/order/data_disk/change/preview",
                Some(&payload),
            )
            .unwrap_or_else(|e| json!({"code": "NetworkError", "msg": e}));
        if d["code"].as_str() == Some("Success") {
            let max_exp_gb = d["data"]["max_expand_size"].as_i64().unwrap_or(0) / api::BYTES_PER_GB;
            let max_shr_gb = d["data"]["max_shrink_size"].as_i64().unwrap_or(0) / api::BYTES_PER_GB;
            let daily_yuan = d["data"]["data_disk_deal_daily_price"]
                .as_f64()
                .unwrap_or(0.0)
                / 1000.0;
            let deal_yuan = d["data"]["deal_price"].as_f64().unwrap_or(0.0) / 1000.0;
            d["summary"] = json!({
                "cur_expand_gb": cur_expand_bytes / api::BYTES_PER_GB,
                "max_expand_gb": max_exp_gb,
                "max_shrink_gb": max_shr_gb,
                "daily_price_yuan": daily_yuan,
                "deal_price_yuan": deal_yuan,
            });
        }
        send_json(req, d);
    } else {
        if is_shrink && delta_bytes > cur_expand_bytes {
            send_json(
                req,
                json!({
                    "code": "BadRequest",
                    "msg": format!("缩容容量不能超过当前付费扩容容量({}GB)", cur_expand_bytes / api::BYTES_PER_GB)
                }),
            );
            return;
        }
        let payload = json!({
            "change_size": delta_bytes,
            "data_disk_expand_size": delta_bytes,
            "instance_uuid": uuid,
            "machine_id": machine_id,
            "opt_type": opt_type,
        });
        let d = sess
            .sub_api(cfg, "/api/v1/order/data_disk/change", Some(&payload))
            .unwrap_or_else(|e| json!({"code": "NetworkError", "msg": e}));
        ctx.event(
            "info",
            &format!(
                "实例 {} 数据盘{} {}GB -> {} {}",
                short_uuid(&uuid),
                if is_shrink { "缩容" } else { "扩容" },
                change_gb,
                d["code"].as_str().unwrap_or(""),
                d["msg"].as_str().unwrap_or("")
            ),
        );
        loops::wake_refresher();
        let _ = loops::wallet_once(ctx, sess, cfg);
        send_json(req, d);
    }
}

fn api_instance_change_config(
    ctx: &Arc<Ctx>,
    sess: &Arc<Sessions>,
    cfg: &Arc<Config>,
    req: tiny_http::Request,
    body: &Value,
) {
    let uuid = str_field(body, "uuid");
    let new_gpu = body.get("gpu_num").and_then(|v| v.as_i64()).unwrap_or(0);
    if !valid_uuid_param(&uuid) || new_gpu < 1 {
        send_json(
            req,
            json!({"code": "BadRequest", "msg": "请提供有效的 uuid 与目标 GPU 卡数(>=1)"}),
        );
        return;
    }
    let cur_gpu = {
        let st = ctx.state.lock().unwrap();
        st["instances"]
            .as_array()
            .and_then(|a| a.iter().find(|x| x["uuid"].as_str() == Some(uuid.as_str())))
            .and_then(|x| x["req_gpu"].as_i64())
            .unwrap_or(0)
    };
    if cur_gpu == new_gpu {
        send_json(
            req,
            json!({"code": "BadRequest", "msg": "目标卡数与当前实例卡数相同"}),
        );
        return;
    }
    let op_type = if let Some(explicit) = body
        .get("operate_type")
        .and_then(|v| v.as_str())
        .filter(|&s| s == "improve_configuration" || s == "reduce_configuration")
    {
        explicit
    } else if new_gpu > cur_gpu {
        "improve_configuration"
    } else {
        "reduce_configuration"
    };
    let payload = json!({
        "operate_type": op_type,
        "gpu_num": new_gpu,
        "instance_uuid": uuid,
        "coupon_id_list": [],
    });
    let d = sess
        .sub_api(cfg, "/api/v1/order/instance/change", Some(&payload))
        .unwrap_or_else(|e| json!({"code": "NetworkError", "msg": e}));
    ctx.event(
        "info",
        &format!(
            "实例 {} 升降配置({} -> {}卡) -> {} {}",
            short_uuid(&uuid),
            cur_gpu,
            new_gpu,
            d["code"].as_str().unwrap_or(""),
            d["msg"].as_str().unwrap_or("")
        ),
    );
    loops::wake_refresher();
    send_json(req, d);
}

fn api_instance_reset(
    ctx: &Arc<Ctx>,
    sess: &Arc<Sessions>,
    cfg: &Arc<Config>,
    req: tiny_http::Request,
    body: &Value,
) {
    let uuid = str_field(body, "uuid");
    if !valid_uuid_param(&uuid) {
        send_json(req, json!({"code": "BadRequest", "msg": "无效的 uuid"}));
        return;
    }
    let d = sess
        .sub_api(
            cfg,
            "/api/v1/instance/init",
            Some(&json!({"instance_uuid": uuid})),
        )
        .unwrap_or_else(|e| json!({"code": "NetworkError", "msg": e}));
    if d["code"] == "Success" {
        forget_instance_key(&uuid);
    }
    ctx.event(
        "power",
        &format!(
            "重置系统盘 {} -> {} {}",
            short_uuid(&uuid),
            d["code"].as_str().unwrap_or(""),
            d["msg"].as_str().unwrap_or("")
        ),
    );
    loops::wake_refresher();
    send_json(req, d);
}

fn api_instance_change_image(
    ctx: &Arc<Ctx>,
    sess: &Arc<Sessions>,
    cfg: &Arc<Config>,
    req: tiny_http::Request,
    body: &Value,
) {
    let uuid = str_field(body, "uuid");
    if !valid_uuid_param(&uuid) {
        send_json(req, json!({"code": "BadRequest", "msg": "无效的 uuid"}));
        return;
    }
    let base_img = str_field(body, "base_image_uuid");
    let priv_img = str_field(body, "private_image_uuid");
    let rep_uuid = str_field(body, "reproduction_uuid");
    let rep_id = body
        .get("reproduction_id")
        .and_then(|v| v.as_i64())
        .unwrap_or(0);
    let mut payload = json!({ "instance_uuid": uuid });
    if !priv_img.is_empty() {
        payload["private_image_uuid"] = json!(priv_img);
    } else if !rep_uuid.is_empty() {
        payload["reproduction_uuid"] = json!(rep_uuid);
        payload["reproduction_id"] = json!(rep_id);
    } else if !base_img.is_empty() {
        payload["base_image_uuid"] = json!(base_img);
    } else {
        send_json(
            req,
            json!({"code": "BadRequest", "msg": "请选择要更换的镜像"}),
        );
        return;
    }
    let d1 = match sess.sub_api(cfg, "/api/v1/instance/change_image", Some(&payload)) {
        Ok(d) => d,
        Err(e) => {
            send_json(req, json!({"code": "NetworkError", "msg": e}));
            return;
        }
    };
    if d1["code"].as_str() != Some("Success") {
        send_json(req, d1);
        return;
    }
    // 官方流程: change_image 成功后必须立即调用 instance/init 重置系统盘使新镜像生效
    let d2 = sess
        .sub_api(
            cfg,
            "/api/v1/instance/init",
            Some(&json!({"instance_uuid": uuid})),
        )
        .unwrap_or_else(|e| json!({"code": "NetworkError", "msg": e}));
    if d2["code"] == "Success" {
        forget_instance_key(&uuid);
    }
    ctx.event(
        "power",
        &format!(
            "更换镜像并重置系统 {} -> {} {}",
            short_uuid(&uuid),
            d2["code"].as_str().unwrap_or(""),
            d2["msg"].as_str().unwrap_or("")
        ),
    );
    loops::wake_refresher();
    send_json(req, d2);
}

fn api_instance_save_image(
    ctx: &Arc<Ctx>,
    sess: &Arc<Sessions>,
    cfg: &Arc<Config>,
    req: tiny_http::Request,
    body: &Value,
) {
    let uuid = str_field(body, "uuid");
    let name = str_field(body, "image_name");
    let try_again = body
        .get("try_again")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    if !valid_uuid_param(&uuid) || name.is_empty() {
        send_json(
            req,
            json!({"code": "BadRequest", "msg": "请提供实例 uuid 与镜像名称"}),
        );
        return;
    }
    let d = sess
        .sub_api(
            cfg,
            "/api/v1/instance/image/save",
            Some(&json!({
                "instance_uuid": uuid,
                "image_name": name,
                "try_again": try_again,
            })),
        )
        .unwrap_or_else(|e| json!({"code": "NetworkError", "msg": e}));
    ctx.event(
        "info",
        &format!(
            "保存实例 {} 为私有镜像 \"{}\" -> {} {}",
            short_uuid(&uuid),
            name,
            d["code"].as_str().unwrap_or(""),
            d["msg"].as_str().unwrap_or("")
        ),
    );
    let _ = loops::private_images_once(ctx, sess, cfg);
    send_json(req, d);
}

fn api_instance_clone(
    ctx: &Arc<Ctx>,
    sess: &Arc<Sessions>,
    cfg: &Arc<Config>,
    req: tiny_http::Request,
    body: &Value,
) {
    let uuid = str_field(body, "uuid");
    if !valid_uuid_param(&uuid) {
        send_json(
            req,
            json!({"code": "BadRequest", "msg": "无效的源实例 uuid"}),
        );
        return;
    }
    let snap = match sess.sub_api(
        cfg,
        &format!("/api/v1/instance/snapshot?instance_uuid={}", uuid),
        None,
    ) {
        Ok(s) if s["code"].as_str() == Some("Success") => s["data"].clone(),
        Ok(s) => {
            send_json(req, s);
            return;
        }
        Err(e) => {
            send_json(req, json!({"code": "NetworkError", "msg": e}));
            return;
        }
    };
    let dst_mid = {
        let m = str_field(body, "dst_machine_id");
        if m.is_empty() {
            snap["machine_id"]
                .as_str()
                .or_else(|| snap["machine"]["machine_id"].as_str())
                .unwrap_or("")
                .to_string()
        } else {
            m
        }
    };
    if dst_mid.is_empty() {
        send_json(
            req,
            json!({"code": "BadRequest", "msg": "无法确定目标主机 machine_id"}),
        );
        return;
    }
    let ct = body
        .get("charge_type")
        .and_then(|v| v.as_str())
        .filter(|&s| matches!(s, "payg" | "daily" | "weekly" | "monthly"))
        .unwrap_or("payg");
    let gpu_num = body
        .get("gpu_num")
        .and_then(|v| v.as_i64())
        .or_else(|| snap["req_gpu_amount"].as_i64())
        .unwrap_or(1)
        .max(1);
    let duration = body
        .get("duration")
        .and_then(|v| v.as_i64())
        .unwrap_or(1)
        .max(1);
    let expand_bytes = if let Some(gb) = body.get("expand_data_disk_gb").and_then(|v| v.as_i64()) {
        api::gb_to_bytes(gb.max(0))
    } else {
        snap["expand_data_disk_size"]
            .as_i64()
            .or_else(|| snap["data_disk_expand_size"].as_i64())
            .unwrap_or(0)
            .max(0)
    };
    let copy_data_disk = body
        .get("copy_data_disk")
        .and_then(|v| v.as_bool())
        .unwrap_or(true);
    let name = {
        let n = str_field(body, "instance_name");
        if n.is_empty() {
            let src_n = snap["instance_name"]
                .as_str()
                .or_else(|| snap["name"].as_str())
                .unwrap_or("inst");
            format!("{}-clone", src_n)
        } else {
            n
        }
    };
    let cg_info = if snap["cg_application_info"].is_object() {
        snap["cg_application_info"].clone()
    } else {
        json!({"image_name": "", "current_version_id": 0, "current_version": "", "image_id": 0})
    };
    let payload = json!({
        "instance_uuid": uuid,
        "instance_info": {
            "machine_id": dst_mid,
            "charge_type": ct,
            "req_gpu_amount": gpu_num,
            "base_image_uuid": snap["base_image_uuid"].as_str().unwrap_or(""),
            "instance_name": name,
            "private_image_uuid": snap["private_image_uuid"].as_str().unwrap_or(""),
            "reproduction_uuid": snap["reproduction_uuid"].as_str().unwrap_or(""),
            "cg_application_uuid": snap["cg_application_uuid"].as_str().unwrap_or(""),
            "cg_application_info": cg_info,
            "expand_data_disk": expand_bytes,
            "copy_data_disk_after_clone": copy_data_disk,
            "keep_src_user_service_address_after_clone": false,
            "reproduction_id": snap["reproduction_id"].as_i64().unwrap_or(0),
            "ft_sparse": snap["ft_sparse"].as_bool().unwrap_or(false),
        },
        "price_info": {
            "coupon_id_list": [],
            "machine_id": dst_mid,
            "charge_type": ct,
            "duration": duration,
            "num": gpu_num,
            "expand_data_disk": expand_bytes,
        }
    });
    let is_payg = ct == "payg";
    let path = if is_payg {
        "/api/v1/sub_user/order/instance/clone/payg"
    } else {
        "/api/v1/sub_user/order/instance/clone/prepay"
    };
    // 单次克隆下单, 超时绝不自动重放
    match sess.sub_call_method(cfg, "POST", path, Some(&payload)) {
        Ok((mut d, status)) if status < 500 && status != 408 => {
            let code = d["code"].as_str().unwrap_or("").to_string();
            let msg = d["msg"].as_str().unwrap_or("").to_string();
            ctx.event(
                "rent",
                &format!(
                    "克隆实例 {} -> {} x{} -> {} {}",
                    short_uuid(&uuid),
                    dst_mid,
                    gpu_num,
                    code,
                    msg
                ),
            );
            if !is_payg
                && code == "Success"
                && body
                    .get("auto_pay")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(true)
            {
                let order_uuid = d["data"]["uuid"]
                    .as_str()
                    .or_else(|| d["data"].as_str())
                    .unwrap_or("")
                    .to_string();
                if !order_uuid.is_empty() {
                    if let Ok(pay_res) = sess.sub_api_method(
                        cfg,
                        "PUT",
                        "/api/v1/order/pay",
                        Some(&json!({"order_uuid": order_uuid})),
                    ) {
                        d["pay_result"] = pay_res;
                    }
                }
            }
            loops::wake_refresher();
            let _ = loops::wallet_once(ctx, sess, cfg);
            send_json(req, d);
        }
        Ok((_, status)) => {
            loops::wake_refresher();
            send_json(
                req,
                json!({"code": "OrderUncertain", "msg": format!("克隆请求返回 HTTP {}，请核对实例列表", status)}),
            );
        }
        Err(e) => {
            loops::wake_refresher();
            send_json(
                req,
                json!({"code": "OrderUncertain", "msg": format!("克隆请求超时或异常({})，请核对实例列表", e)}),
            );
        }
    }
}

fn api_instance_protocol(
    ctx: &Arc<Ctx>,
    sess: &Arc<Sessions>,
    cfg: &Arc<Config>,
    req: tiny_http::Request,
    body: &Value,
) {
    let uuid = str_field(body, "uuid");
    if !valid_uuid_param(&uuid) {
        send_json(req, json!({"code": "BadRequest", "msg": "无效的 uuid"}));
        return;
    }
    let p6006 = body
        .get("protocol_6006")
        .or_else(|| body.get("service_6006_port_protocol"))
        .and_then(|v| v.as_str())
        .filter(|&s| s == "http" || s == "tcp")
        .unwrap_or("http");
    let p6008 = body
        .get("protocol_6008")
        .or_else(|| body.get("service_6008_port_protocol"))
        .and_then(|v| v.as_str())
        .filter(|&s| s == "http" || s == "tcp")
        .unwrap_or("http");
    let d = sess
        .sub_api(
            cfg,
            "/api/v1/instance/change_protocol",
            Some(&json!({
                "instance_uuid": uuid,
                "service_6006_port_protocol": p6006,
                "service_6008_port_protocol": p6008,
            })),
        )
        .unwrap_or_else(|e| json!({"code": "NetworkError", "msg": e}));
    ctx.event(
        "info",
        &format!(
            "修改实例 {} 自定义服务协议(6006={}, 6008={}) -> {}",
            short_uuid(&uuid),
            p6006,
            p6008,
            d["code"].as_str().unwrap_or("")
        ),
    );
    loops::wake_refresher();
    send_json(req, d);
}

// ==================== SSH 实例凭证 / 本地终端直连 / 内置快捷执行 / 密码修改 ====================

fn instance_web_urls(uuid: &str) -> Value {
    if !valid_uuid_param(uuid) {
        return json!({"code": "BadRequest", "msg": "无效的 uuid"});
    }
    let vault = loops::pw_cred().lock().unwrap();
    match vault.get(uuid) {
        Some(c) => json!({"code": "Success", "data": {
            "jupyter_url": c["jupyter_url"], "autopanel_url": c["autopanel_url"],
        }}),
        None => json!({"code": "NotReady", "msg": "请先刷新实例列表"}),
    }
}

fn forget_instance_key(uuid: &str) {
    if let Some(c) = loops::pw_cred().lock().unwrap().get(uuid) {
        if let Ok((host, port)) = ssh_address(c) {
            crate::ssh::clear_known_host(&host, port);
        }
    }
}

struct SshCred {
    host: String,
    port: u16,
    password: String,
}

fn resolve_ssh_cred(uuid: &str) -> Result<SshCred, &'static str> {
    if uuid.is_empty() {
        return Err("缺少实例 uuid");
    }
    let c = loops::pw_cred()
        .lock()
        .unwrap()
        .get(uuid)
        .cloned()
        .ok_or("未找到该实例的 SSH 凭证（请确认实例已开机且刷新成功）")?;
    let (host, port) = ssh_address(&c)?;
    let pass = c["root_password"]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or("暂无可用 SSH 密码")?
        .to_owned();
    Ok(SshCred {
        host,
        port,
        password: pass,
    })
}

fn ssh_address(c: &Value) -> Result<(String, u16), &'static str> {
    let host = c["proxy_host"].as_str().unwrap_or("").trim().to_string();
    let port_u64 = c["ssh_port"]
        .as_u64()
        .or_else(|| c["ssh_port"].as_str().and_then(|s| s.trim().parse().ok()))
        .unwrap_or(0);
    if host.is_empty() || !(1..=65535).contains(&port_u64) {
        return Err("实例当前处于关机或初始化状态，暂无可用 SSH 地址与密码");
    }
    if !host
        .chars()
        .all(|ch| ch.is_ascii_alphanumeric() || ch == '.' || ch == '-')
    {
        return Err("SSH 主机名格式异常");
    }
    Ok((host, port_u64 as u16))
}

fn api_instance_ssh_cred(req: tiny_http::Request, body: &Value) {
    let uuid = str_field(body, "uuid");
    match resolve_ssh_cred(&uuid) {
        Ok(c) => {
            let ssh_cmd = format!("ssh -p {} root@{}", c.port, c.host);
            let tunnel_6006 = format!(
                "ssh -CN -L 127.0.0.1:6006:127.0.0.1:6006 root@{} -p {}",
                c.host, c.port
            );
            let tunnel_6008 = format!(
                "ssh -CN -L 127.0.0.1:6008:127.0.0.1:6008 root@{} -p {}",
                c.host, c.port
            );
            send_json(
                req,
                json!({
                    "code": "Success",
                    "data": {
                        "host": c.host,
                        "port": c.port,
                        "user": "root",
                        "password": c.password,
                        "ssh_command": ssh_cmd,
                        "tunnel_6006_cmd": tunnel_6006,
                        "tunnel_6008_cmd": tunnel_6008,
                    }
                }),
            );
        }
        Err(msg) => send_json(req, json!({"code": "NotReady", "msg": msg})),
    }
}

fn api_instance_ssh_terminal(ctx: &Arc<Ctx>, req: tiny_http::Request, body: &Value) {
    let uuid = str_field(body, "uuid");
    let cred = match resolve_ssh_cred(&uuid) {
        Ok(c) => c,
        Err(msg) => {
            send_json(req, json!({"code": "NotReady", "msg": msg}));
            return;
        }
    };
    let alias = instance_alias(ctx, &uuid);
    let port = cred.port.to_string();
    let target = format!("root@{}", cred.host);
    let launched = std::process::Command::new("wt.exe")
        .args(["ssh.exe", "-p", &port, &target])
        .env_remove("AUTODL_GUARD_API_TOKEN")
        .spawn()
        .or_else(|_| {
            std::process::Command::new("cmd.exe")
                .args([
                    "/d",
                    "/c",
                    "start",
                    "AutoDL SSH",
                    "ssh.exe",
                    "-p",
                    &port,
                    &target,
                ])
                .env_remove("AUTODL_GUARD_API_TOKEN")
                .spawn()
        });

    match launched {
        Ok(_) => {
            ctx.event(
                "info",
                &format!(
                    "已拉起本地 SSH 终端连接 {} ({}:{})",
                    alias, cred.host, cred.port
                ),
            );
            send_json(
                req,
                json!({
                    "code": "Success",
                    "data": {
                        "host": cred.host,
                        "port": cred.port,
                        "ssh_command": format!("ssh -p {} root@{}", cred.port, cred.host),
                    }
                }),
            );
        }
        Err(e) => send_json(
            req,
            json!({"code": "LaunchError", "msg": format!("启动本地终端失败: {}", e)}),
        ),
    }
}

fn api_instance_ssh_exec(ctx: &Arc<Ctx>, req: tiny_http::Request, body: &Value) {
    let uuid = str_field(body, "uuid");
    let cmd = body
        .get("cmd")
        .or_else(|| body.get("command"))
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    if cmd.is_empty() {
        send_json(
            req,
            json!({"code": "BadRequest", "msg": "请输入要执行的命令"}),
        );
        return;
    }
    let cred = match resolve_ssh_cred(&uuid) {
        Ok(c) => c,
        Err(msg) => {
            send_json(req, json!({"code": "NotReady", "msg": msg}));
            return;
        }
    };
    let timeout_secs = body
        .get("timeout_secs")
        .and_then(|v| v.as_u64())
        .unwrap_or(25)
        .clamp(2, 120);
    let t0 = Instant::now();
    match crate::ssh::exec_timeout(&cred.host, cred.port, &cred.password, &cmd, timeout_secs) {
        Ok(out) => {
            let elapsed_ms = t0.elapsed().as_millis() as u64;
            send_json(
                req,
                json!({
                    "code": "Success",
                    "data": {
                        "output": out,
                        "elapsed_ms": elapsed_ms,
                        "host": cred.host,
                        "port": cred.port,
                    }
                }),
            );
        }
        Err(e) => {
            ctx.log(&format!("ssh_exec {} error: {}", short_uuid(&uuid), e));
            send_json(req, json!({"code": "SshError", "msg": e}));
        }
    }
}

fn api_instance_ssh_pwd(
    ctx: &Arc<Ctx>,
    sess: &Arc<Sessions>,
    cfg: &Arc<Config>,
    req: tiny_http::Request,
    body: &Value,
) {
    let uuid = str_field(body, "uuid");
    if !valid_uuid_param(&uuid) {
        send_json(req, json!({"code": "BadRequest", "msg": "无效的 uuid"}));
        return;
    }
    // new_pwd 为空字符串表示由平台自动重新生成随机密码
    let new_pwd = body
        .get("new_pwd")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let d = sess
        .sub_api_method(
            cfg,
            "PUT",
            "/api/v1/instance/ssh_pwd",
            Some(&json!({"instance_uuid": uuid, "new_pwd": new_pwd})),
        )
        .unwrap_or_else(|e| json!({"code": "NetworkError", "msg": e}));
    ctx.event(
        "info",
        &format!(
            "修改实例 {} SSH 登录密码({}) -> {}",
            short_uuid(&uuid),
            if new_pwd.is_empty() {
                "平台随机生成"
            } else {
                "自定义"
            },
            d["code"].as_str().unwrap_or("")
        ),
    );
    loops::wake_refresher();
    send_json(req, d);
}

// ==================== 私有镜像重命名与删除 ====================

fn api_private_image_rename(
    ctx: &Arc<Ctx>,
    sess: &Arc<Sessions>,
    cfg: &Arc<Config>,
    req: tiny_http::Request,
    body: &Value,
) {
    let id = body
        .get("image_id")
        .or_else(|| body.get("id"))
        .and_then(|v| v.as_i64())
        .unwrap_or(0);
    let name = str_field(body, "image_name");
    if id <= 0 || name.is_empty() {
        send_json(
            req,
            json!({"code": "BadRequest", "msg": "请提供有效的 image_id 与新名称"}),
        );
        return;
    }
    let d = sess
        .sub_api(
            cfg,
            "/api/v1/image/private/update",
            Some(&json!({"image_id": id, "image_name": name})),
        )
        .unwrap_or_else(|e| json!({"code": "NetworkError", "msg": e}));
    let _ = loops::private_images_once(ctx, sess, cfg);
    send_json(req, d);
}

fn api_private_image_delete(
    ctx: &Arc<Ctx>,
    sess: &Arc<Sessions>,
    cfg: &Arc<Config>,
    req: tiny_http::Request,
    body: &Value,
) {
    let id = body
        .get("image_id")
        .or_else(|| body.get("id"))
        .and_then(|v| v.as_i64())
        .unwrap_or(0);
    if id <= 0 {
        send_json(req, json!({"code": "BadRequest", "msg": "无效的 image_id"}));
        return;
    }
    let d = sess
        .sub_api_method(
            cfg,
            "DELETE",
            "/api/v1/image/private/delete",
            Some(&json!({"image_id": id})),
        )
        .unwrap_or_else(|e| json!({"code": "NetworkError", "msg": e}));
    ctx.event(
        "info",
        &format!(
            "删除私有镜像 #{} -> {}",
            id,
            d["code"].as_str().unwrap_or("")
        ),
    );
    let _ = loops::private_images_once(ctx, sess, cfg);
    send_json(req, d);
}

// ==================== 通用 AutoDL 子账号开放透传接口(留给外部脚本/二次开发) ====================

fn api_autodl_passthrough(
    sess: &Arc<Sessions>,
    cfg: &Arc<Config>,
    req: tiny_http::Request,
    body: &Value,
) {
    let method = body
        .get("method")
        .and_then(|v| v.as_str())
        .unwrap_or("GET")
        .trim()
        .to_ascii_uppercase();
    if !matches!(method.as_str(), "GET" | "POST" | "PUT" | "DELETE") {
        send_json(
            req,
            json!({"code": "BadRequest", "msg": "method 仅支持 GET / POST / PUT / DELETE"}),
        );
        return;
    }
    let path = str_field(body, "path");
    if path.is_empty()
        || path.contains("..")
        || path.contains("://")
        || path.chars().any(char::is_whitespace)
    {
        send_json(
            req,
            json!({"code": "BadRequest", "msg": "无效的 AutoDL API 路径(示例: /api/v1/wallet/balance)"}),
        );
        return;
    }
    let sub_body = body.get("body").filter(|v| !v.is_null());
    match sess.sub_api_method(cfg, &method, &path, sub_body) {
        Ok(d) => send_json(req, d),
        Err(e) => send_json(req, json!({"code": "NetworkError", "msg": e})),
    }
}

fn api_endpoints_catalog() -> Value {
    json!({
        "code": "Success",
        "service": "AutoDLGuardRust Local REST API",
        "version": env!("CARGO_PKG_VERSION"),
        "base_url": format!("http://127.0.0.1:{}", port()),
        "endpoints": [
            {"method": "GET",  "path": "/api/state",                  "desc": "获取全局状态快照(实例/市场/抢卡任务/镜像/钱包/守护状态/事件日志)"},
            {"method": "GET",  "path": "/api/metrics",                "desc": "获取进程 PID、内存占用与累计 API 字节流量指标"},
            {"method": "GET",  "path": "/api/endpoints",              "desc": "获取本机开放 REST API 接口目录与参数说明"},
            {"method": "GET",  "path": "/api/test_notify",            "desc": "触发本地测试通知"},
            {"method": "POST", "path": "/api/instance/web_urls",     "desc": "按需读取 JupyterLab 与 AutoPanel 登录链接 {uuid}"},
            {"method": "POST", "path": "/api/login",                  "desc": "切换或重新登录子账号 {account, password}"},
            {"method": "POST", "path": "/api/settings",               "desc": "更新关机守护参数与自定义卡型 {guard_enabled, idle_minutes, watch_interval, busy_gpu_util, busy_gpu_mem, custom_gpus}"},
            {"method": "POST", "path": "/api/scan",                   "desc": "按需扫描算力市场 {specs:[], regions:[], charge_type:'payg'|'daily'|'weekly'|'monthly', min_idle_gpu:1, mount_net_disk:false}"},
            {"method": "POST", "path": "/api/rent",                   "desc": "创建/租用指定机器实例(支持按量复核下单与包日/周/月预付费, 支持扩容数据盘与基础/私有/社区镜像)"},
            {"method": "POST", "path": "/api/grab/new",               "desc": "新建多卡自动抢卡任务(无默认 4090, 必须显式传 gpus 数组或 ['all'], 支持 expand_data_disk_gb / mount_net_disk / 三类镜像)"},
            {"method": "POST", "path": "/api/grab/stop",              "desc": "暂停抢卡任务 {id}"},
            {"method": "POST", "path": "/api/grab/resume",            "desc": "恢复已停止的抢卡任务 {id}"},
            {"method": "POST", "path": "/api/grab/del",               "desc": "删除抢卡任务 {id}"},
            {"method": "POST", "path": "/api/grab/clear_stopped",     "desc": "批量清理已停止且无需人工核账的任务"},
            {"method": "POST", "path": "/api/grab/guard",             "desc": "切换抢卡任务关联实例的关机守护 {id, guard}"},
            {"method": "POST", "path": "/api/instance/refresh",       "desc": "立即触发实例列表与钱包余额刷新"},
            {"method": "POST", "path": "/api/power",                  "desc": "实例开关机 {uuid, on:true|false, mode?:'non_gpu'}"},
            {"method": "POST", "path": "/api/instance/power_non_gpu", "desc": "无卡模式开机(¥0.10/时) {uuid}"},
            {"method": "POST", "path": "/api/instance/restart",       "desc": "重启运行中实例 {uuid}"},
            {"method": "POST", "path": "/api/instance/recreate",      "desc": "创建失败实例重试创建 {uuid}"},
            {"method": "POST", "path": "/api/release",                "desc": "释放(销毁)实例 {uuid}"},
            {"method": "POST", "path": "/api/instance/guard",         "desc": "单实例独立开关智能关机守护 {uuid, guard}"},
            {"method": "POST", "path": "/api/instance/rename",        "desc": "修改实例备注名 {uuid, name}"},
            {"method": "POST", "path": "/api/instance/timed_shutdown","desc": "设置或取消官方定时关机 {uuid, shutdown_at:'YYYY-MM-DD HH:mm'|''}"},
            {"method": "POST", "path": "/api/instance/detail",        "desc": "查询实例完整规格快照与详情 {uuid}"},
            {"method": "POST", "path": "/api/instance/monitor",       "desc": "查询实例实时 CPU/内存/系统盘/数据盘监控 {uuid}"},
            {"method": "POST", "path": "/api/instance/disk_preview",  "desc": "数据盘在线扩容/缩容价格与上限预览 {uuid, opt_type:'expand'|'shrink', change_gb}"},
            {"method": "POST", "path": "/api/instance/disk_change",   "desc": "执行数据盘在线扩容/缩容 {uuid, opt_type:'expand'|'shrink', change_gb}"},
            {"method": "POST", "path": "/api/instance/change_config", "desc": "关机按量实例升降 GPU 卡数 {uuid, gpu_num}"},
            {"method": "POST", "path": "/api/instance/reset",         "desc": "重置系统盘(保留 /root/autodl-tmp 数据盘) {uuid}"},
            {"method": "POST", "path": "/api/instance/change_image",  "desc": "更换镜像并重置系统 {uuid, base_image_uuid|private_image_uuid|reproduction_uuid, reproduction_id}"},
            {"method": "POST", "path": "/api/instance/save_image",    "desc": "关机实例保存为私有镜像 {uuid, image_name}"},
            {"method": "POST", "path": "/api/instance/clone",         "desc": "同区克隆关机实例 {uuid, dst_machine_id?, gpu_num?, charge_type?, expand_data_disk_gb?, copy_data_disk?, instance_name?}"},
            {"method": "POST", "path": "/api/instance/protocol",      "desc": "关机实例修改 6006/6008 端口协议 {uuid, protocol_6006:'http'|'tcp', protocol_6008:'http'|'tcp'}"},
            {"method": "POST", "path": "/api/instance/ssh_cred",      "desc": "读取实例 SSH 登录指令、root 密码与 6006/6008 隧道转发命令 {uuid}"},
            {"method": "POST", "path": "/api/instance/ssh_terminal",  "desc": "一键拉起本机 ssh.exe 直连实例 {uuid}"},
            {"method": "POST", "path": "/api/instance/ssh_exec",      "desc": "通过内置 russh 客户端在实例内执行 Shell 命令并返回输出 {uuid, cmd, timeout_secs?}"},
            {"method": "POST", "path": "/api/instance/ssh_pwd",       "desc": "修改或随机重置实例 SSH 密码 {uuid, new_pwd:''|'CustomPwd...'}"},
            {"method": "POST", "path": "/api/images/refresh",         "desc": "同步平台地区目录、基础镜像、私有镜像与社区热门镜像"},
            {"method": "POST", "path": "/api/image/private/list",     "desc": "刷新并返回我的私有镜像列表与免费/付费存储额度"},
            {"method": "POST", "path": "/api/image/private/rename",   "desc": "重命名私有镜像 {image_id, image_name}"},
            {"method": "POST", "path": "/api/image/private/delete",   "desc": "删除私有镜像 {image_id}"},
            {"method": "POST", "path": "/api/image/cg/search",        "desc": "搜索 CodeWithGPU 社区镜像 {query}"},
            {"method": "POST", "path": "/api/autodl/call",            "desc": "通用已鉴权 AutoDL 子账号 API 透传接口 {method:'GET'|'POST'|'PUT'|'DELETE', path:'/api/v1/...', body?}"},
        ]
    })
}

fn api_login(
    ctx: &Arc<Ctx>,
    sess: &Arc<Sessions>,
    cfg: &Arc<Config>,
    req: tiny_http::Request,
    body: &Value,
) {
    let mut acct = str_field(body, "account");
    let pw = body
        .get("password")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    // 只输前缀(如 subuser)时, 自动补全当前主账号域名
    let cur_acct = sess.effective_cfg(cfg).account;
    if !acct.is_empty() && !acct.contains('@') {
        if let Some(domain) = cur_acct.splitn(2, '@').nth(1) {
            acct = format!("{}@{}", acct, domain);
        }
    }
    if acct.is_empty() || pw.is_empty() {
        send(
            req,
            400,
            json!({"error": "账号和密码不能为空"})
                .to_string()
                .into_bytes(),
            "application/json",
        );
        return;
    }
    if let Err(msg) = Sessions::try_login(&acct, &pw) {
        send(
            req,
            200,
            json!({"error": msg}).to_string().into_bytes(),
            "application/json",
        );
        return;
    }
    // Serialize disk and in-memory changes from concurrent login requests.
    static LOGIN: std::sync::Mutex<()> = std::sync::Mutex::new(());
    {
        let _login = LOGIN.lock().unwrap();
        if let Err(ex) = api::save_config(&ctx.base, &acct, &pw) {
            ctx.log(&format!("save config error: {}", ex));
            return send_json(
                req,
                json!({"error":"无法加密或保存 config.json，请检查目录写入权限"}),
            );
        }
        sess.set_credentials(ctx, &acct, &pw);
    }
    // 立即同步新子账号钱包、地区权限、实例列表与镜像目录
    loops::sync_regions_and_permissions(ctx, sess, cfg);
    let _ = loops::wallet_once(ctx, sess, cfg);
    let _ = loops::private_images_once(ctx, sess, cfg);
    if ctx.state.lock().unwrap()["images"]
        .as_array()
        .is_none_or(|a| a.is_empty())
    {
        let (c2, s2, g2) = (ctx.clone(), sess.clone(), cfg.clone());
        std::thread::spawn(move || loops::images_once(&c2, &s2, &g2));
    }
    loops::wake_refresher();
    ctx.event("login", "已切换登录子账号");
    send_json(req, json!({"code": "Success"}));
}

pub fn start_background(ctx: Arc<Ctx>, sess: Arc<Sessions>, cfg: Arc<Config>, test_mode: bool) {
    ctx.load_state();
    // 与 Python session() 一致: 登录后把当前子账号写进 state
    ctx.state.lock().unwrap()["account"] = json!(cfg.account);
    ctx.event("info", &format!("服务启动 http://127.0.0.1:{}", port()));
    std::thread::spawn({
        let (ctx, sess, cfg) = (ctx.clone(), sess.clone(), cfg.clone());
        move || loops::refresher(ctx, sess, cfg, test_mode)
    });
    std::thread::spawn({
        let (ctx, sess, cfg) = (ctx.clone(), sess.clone(), cfg.clone());
        move || loops::market_loop(ctx, sess, cfg, test_mode)
    });
    std::thread::spawn({
        let (ctx, sess, cfg) = (ctx.clone(), sess.clone(), cfg.clone());
        move || loops::images_loop(ctx, sess, cfg)
    });
    std::thread::spawn({
        let (ctx, sess, cfg) = (ctx.clone(), sess.clone(), cfg.clone());
        move || loops::wallet_loop(ctx, sess, cfg)
    });
    if !test_mode {
        // 测试模式跳过抢机/看护, 避免与正在运行的 Python 实例双开抢机
        std::thread::spawn({
            let (ctx, sess, cfg) = (ctx.clone(), sess.clone(), cfg.clone());
            move || loops::watchdog(ctx, sess, cfg)
        });
    } else {
        ctx.log("TEST MODE: grabber/watchdog 未启动");
    }
}

pub fn port() -> u16 {
    if let Ok(p) = std::env::var("PORT") {
        if let Ok(v) = p.parse() {
            return v;
        }
    }
    // exe 旁的 port.txt 优先(便于 explorer 启动的实例改端口)
    let f = crate::state::base_dir().join("port.txt");
    if let Ok(t) = std::fs::read_to_string(&f) {
        if let Ok(v) = t.trim().parse() {
            return v;
        }
    }
    8765
}

#[cfg(test)]
mod httpd_tests {
    use super::*;

    fn h(name: &str, value: &str) -> Header {
        Header::from_bytes(name, value).unwrap()
    }

    #[test]
    fn host_and_browser_guards_also_protect_html() {
        let guard = HttpGuard::new(9321, None);
        let check = |headers: &[Header]| guard.check("GET", "/", headers);
        for host in ["127.0.0.1", "127.0.0.1:9321", "localhost", "localhost:9321"] {
            assert_eq!(check(&[h("host", host)]), Ok(()));
        }
        assert_eq!(check(&[]), Err(403));
        for host in ["localhost:8765", "localhost.example.com", "0.0.0.0"] {
            assert_eq!(check(&[h("Host", host)]), Err(403));
        }
        let host = h("Host", "localhost:9321");
        assert_eq!(check(&[host.clone(), host.clone()]), Err(400));
        for origin in [
            "null",
            "https://localhost:9321",
            "http://127.0.0.1:80",
            "http://example.com",
        ] {
            assert_eq!(check(&[host.clone(), h("Origin", origin)]), Err(403));
        }
        for origin in ["http://localhost:9321", "http://127.0.0.1:9321"] {
            assert_eq!(check(&[host.clone(), h("Origin", origin)]), Ok(()));
        }
        assert_eq!(check(&[host, h("Sec-Fetch-Site", "cross-site")]), Err(403));
    }

    #[test]
    fn guard_requires_session_or_automation_token_and_json_posts() {
        let guard = HttpGuard::new(8765, Some("automation-secret".into()));
        assert_eq!(guard.session.len(), 64);
        assert!(guard.session.bytes().all(|b| b.is_ascii_hexdigit()));
        assert_ne!(guard.session, HttpGuard::new(8765, None).session);
        let html = guard.html();
        assert!(html.contains(&format!(
            r#"<meta name="guard-token" content="{}">"#,
            guard.session
        )));
        assert!(!html.contains("automation-secret"));
        assert!(!HttpGuard::new(8765, Some(" ".into())).accepts(""));
        let host = h("Host", "127.0.0.1:8765");
        let get = |headers: &[Header]| guard.check("GET", "/api/state", headers);
        assert_eq!(get(std::slice::from_ref(&host)), Err(401));
        assert_eq!(get(&[host.clone(), h("X-Guard-Token", "bad")]), Err(401));
        assert_eq!(
            get(&[host.clone(), h("Authorization", "Basic automation-secret")]),
            Err(401)
        );
        for token in [guard.session.as_str(), "automation-secret"] {
            assert_eq!(get(&[host.clone(), h("X-Guard-Token", token)]), Ok(()));
            assert_eq!(
                get(&[host.clone(), h("Authorization", &format!("Bearer {token}"))]),
                Ok(())
            );
        }
        let mut headers = vec![host, h("X-Guard-Token", &guard.session)];
        let post = |headers: &[Header]| guard.check("POST", "/api/instance/web_urls", headers);
        assert_eq!(post(&headers), Err(415));
        headers.push(h("Content-Type", "text/plain"));
        assert_eq!(post(&headers), Err(415));
        headers[2] = h("Content-Type", "application/json; charset=utf-8");
        assert_eq!(post(&headers), Ok(()));
    }

    #[test]
    fn body_limit_reads_only_one_extra_byte() {
        let data = vec![0; MAX_BODY + 100];
        assert_eq!(read_body(&data[..MAX_BODY]).unwrap().len(), MAX_BODY);
        let mut stream = &data[..];
        assert_eq!(read_body(&mut stream), Err(413));
        assert_eq!(stream.len(), 99);
    }

    #[test]
    fn terminal_arguments_require_a_valid_host_and_port() {
        assert!(
            ssh_address(&json!({"proxy_host":"ssh-demo.example.com","ssh_port":"2222"})).is_ok()
        );
        for host in ["host & echo", "ssh demo", "host;cmd", "a@host", "a%var%"] {
            assert!(ssh_address(&json!({"proxy_host":host,"ssh_port":22})).is_err());
        }
        assert!(ssh_address(&json!({"proxy_host":"host","ssh_port":65536})).is_err());
    }

    #[test]
    fn grab_new_rejects_empty_or_any_gpu_without_defaulting_to_4090() {
        assert!(parse_new_task_gpus(&json!({}), false).is_err());
        assert!(parse_new_task_gpus(&json!({"gpus": []}), false).is_err());
        assert!(parse_new_task_gpus(&json!({"gpu": "any"}), false).is_err());
        assert!(parse_new_task_gpus(&json!({"gpus": ["any", "  "]}), false).is_err());

        // 明确勾选不限卡型("all")或指定了单机(has_machine=true)时才允许 "all"
        assert_eq!(
            parse_new_task_gpus(&json!({"gpus": ["all"]}), false).unwrap(),
            vec!["all".to_string()]
        );
        assert_eq!(
            parse_new_task_gpus(&json!({}), true).unwrap(),
            vec!["all".to_string()]
        );
        assert_eq!(
            parse_new_task_gpus(&json!({"gpus": ["RTX 3090", "A800-80GB"]}), false).unwrap(),
            vec!["RTX 3090".to_string(), "A800-80GB".to_string()]
        );
    }
}
