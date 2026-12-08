//! B站直播 HTTP/WBI 客户端、WebSocket 实时弹幕流、断线退避重连与流量控制调度。

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use tokio::net::TcpStream;
use tokio::task::JoinHandle;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

use crate::codec::{
    decode_frames, encode_auth, encode_heartbeat, parse_command, DecodedFrame, LiveCommand,
};
use crate::filter::{BannedWordFilter, DanmakuRateTracker, GiftComboAggregator, RateLimiter};
use crate::state::{
    parse_cookie_field, parse_own_room_id, push_recent, AccountProfile, BiliConfig, BiliState,
    FeedEntry, FeedKind,
};
use crate::wbi::{extract_key_stem, sign_wbi};

const USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";
const BILI_RISK_352_MSG: &str =
    "B站触发匿名风控（-352）：请在「插件设置」填写浏览器登录后的 B站 Cookie 后重试";
const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(30);
const COMBO_FLUSH_INTERVAL: Duration = Duration::from_millis(300);
const BACKOFF_MIN: Duration = Duration::from_secs(1);
const BACKOFF_MAX: Duration = Duration::from_secs(30);

fn truncate_snippet(raw: &str, max_chars: usize) -> String {
    let compact: String = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    if compact.is_empty() {
        return "<空响应>".to_string();
    }
    let mut out: String = compact.chars().take(max_chars).collect();
    if compact.chars().count() > max_chars {
        out.push('…');
    }
    out
}

pub(crate) fn parse_http_json_response(
    context: &str,
    status: reqwest::StatusCode,
    raw: &str,
) -> Result<Value, String> {
    let snippet = truncate_snippet(raw, 180);
    if !status.is_success() {
        return Err(format!("{context}失败（HTTP {}）：{snippet}", status.as_u16()));
    }
    serde_json::from_str::<Value>(raw).map_err(|e| {
        format!(
            "{context}响应解析失败（HTTP {}，{e}）：{snippet}",
            status.as_u16()
        )
    })
}

async fn read_json_response(resp: reqwest::Response, context: &str) -> Result<Value, String> {
    let status = resp.status();
    let raw = resp
        .text()
        .await
        .map_err(|e| format!("{context}读取响应失败（HTTP {}）：{e}", status.as_u16()))?;
    parse_http_json_response(context, status, &raw)
}

pub(crate) fn format_bili_api_error(context: &str, code: i64, msg: &str) -> String {
    if code == -352 {
        return BILI_RISK_352_MSG.to_string();
    }
    format!("{context}（code={code}）：{msg}")
}

fn merge_cookie_with_buvid3(cookie_opt: Option<&str>, buvid: Option<&str>) -> Option<String> {
    let clean_buvid = buvid.map(str::trim).filter(|s| !s.is_empty());
    match cookie_opt.map(str::trim).filter(|s| !s.is_empty()) {
        Some(c) => {
            if parse_cookie_field(c, "buvid3").is_some() {
                Some(c.to_string())
            } else if let Some(b) = clean_buvid {
                let prefix = c.trim_end_matches(';').trim_end();
                Some(format!("{prefix}; buvid3={b}"))
            } else {
                Some(c.to_string())
            }
        }
        None => clean_buvid.map(|b| format!("buvid3={b}")),
    }
}

pub trait BridgeSink: Send + Sync + 'static {
    fn patch_state(&self, patch: Value);
    fn emit_event(&self, event: &str, data: Value);
}

struct Inner {
    config: BiliConfig,
    state: BiliState,
    recent_feed: VecDeque<FeedEntry>,
    banned_filter: BannedWordFilter,
    rate_limiter: RateLimiter,
    danmaku_tracker: DanmakuRateTracker,
    gift_aggregator: GiftComboAggregator,
    sink: Option<Arc<dyn BridgeSink>>,
    desired_room_id: Option<u64>,
    generation: u64,
    worker: Option<JoinHandle<()>>,
    login_task: Option<JoinHandle<()>>,
}

#[derive(Clone)]
pub struct BiliClient {
    inner: Arc<Mutex<Inner>>,
    http: reqwest::Client,
}

#[derive(Debug, Clone)]
struct RoomInitInfo {
    real_room_id: u64,
    live_status: String,
    title: String,
    popularity: u64,
}

#[derive(Debug, Clone)]
struct DanmuServerInfo {
    token: String,
    ws_urls: Vec<String>,
    uid: u64,
    buvid: Option<String>,
}

type WsStream = WebSocketStream<MaybeTlsStream<TcpStream>>;

fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

fn live_status_str(code: u64) -> String {
    match code {
        1 => "LIVE".to_string(),
        2 => "ROUND".to_string(),
        _ => "PREPARING".to_string(),
    }
}

fn has_valid_sessdata(cookie: Option<&str>) -> bool {
    cookie
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .and_then(|c| parse_cookie_field(c, "SESSDATA"))
        .is_some()
}

impl BiliClient {
    pub fn new(config: BiliConfig) -> Self {
        let banned_filter = BannedWordFilter::from_config_str(&config.banned_words);
        let rate_limiter = RateLimiter::new(config.rate_limit_per_sec);
        let init_state = BiliState {
            logged_in: has_valid_sessdata(config.cookie.as_deref()),
            ..Default::default()
        };
        let http = reqwest::Client::builder()
            .user_agent(USER_AGENT)
            .timeout(Duration::from_secs(12))
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        Self {
            inner: Arc::new(Mutex::new(Inner {
                config,
                state: init_state,
                recent_feed: VecDeque::new(),
                banned_filter,
                rate_limiter,
                danmaku_tracker: DanmakuRateTracker::default(),
                gift_aggregator: GiftComboAggregator::default(),
                sink: None,
                desired_room_id: None,
                generation: 0,
                worker: None,
                login_task: None,
            })),
            http,
        }
    }

    pub fn set_sink(&self, sink: Arc<dyn BridgeSink>) {
        self.inner.lock().unwrap_or_else(|p| p.into_inner()).sink = Some(sink);
    }

    pub fn clear_sink(&self) {
        self.inner.lock().unwrap_or_else(|p| p.into_inner()).sink = None;
    }

    pub fn config(&self) -> BiliConfig {
        self.inner
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .config
            .clone()
    }

    pub fn update_config(&self, cfg: BiliConfig) {
        let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        inner.banned_filter = BannedWordFilter::from_config_str(&cfg.banned_words);
        inner.rate_limiter.set_limit(cfg.rate_limit_per_sec);
        let logged_in = has_valid_sessdata(cfg.cookie.as_deref());
        inner.state.logged_in = logged_in;
        if !logged_in {
            inner.state.account_name = None;
            inner.state.account_uid = None;
            inner.state.own_room_id = None;
            if inner.state.login_stage == "done" {
                inner.state.login_stage = "idle".to_string();
                inner.state.login_message = None;
            }
        }
        inner.config = cfg;
    }

    pub fn has_login_cookie(&self) -> bool {
        let inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        has_valid_sessdata(inner.config.cookie.as_deref())
    }

    pub fn has_account_profile(&self) -> bool {
        let inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        inner.state.account_uid.is_some()
    }

    pub fn set_login_state(&self, stage: &str, message: Option<String>) {
        let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        inner.state.login_stage = stage.to_string();
        inner.state.login_message = message;
    }

    pub fn set_account_profile(&self, profile: AccountProfile) {
        let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        inner.state.logged_in = true;
        inner.state.account_uid = Some(profile.uid);
        inner.state.account_name = Some(profile.name);
        inner.state.own_room_id = profile.own_room_id;
    }

    pub fn clear_account_profile(&self) {
        let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        inner.config.cookie = None;
        inner.state.logged_in = false;
        inner.state.login_stage = "idle".to_string();
        inner.state.login_message = None;
        inner.state.account_uid = None;
        inner.state.account_name = None;
        inner.state.own_room_id = None;
    }

    pub fn replace_login_task(&self, handle: JoinHandle<()>) {
        let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(old) = inner.login_task.replace(handle) {
            old.abort();
        }
    }

    pub fn cancel_login_task(&self) {
        let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(old) = inner.login_task.take() {
            old.abort();
        }
    }

    /// 使用给定 Cookie 查询 B站账号 UID、昵称以及名下直播间号。
    pub async fn fetch_account_profile(&self, cookie: &str) -> Result<AccountProfile, String> {
        let nav_resp = self
            .http
            .get("https://api.bilibili.com/x/web-interface/nav")
            .header("Referer", "https://www.bilibili.com/")
            .header("Cookie", cookie)
            .send()
            .await
            .map_err(|e| format!("查询 B站登录账号失败：{e}"))?;
        let nav_body = read_json_response(nav_resp, "查询 B站登录账号").await?;
        let code = nav_body.get("code").and_then(Value::as_i64).unwrap_or(-1);
        if code != 0 {
            let msg = nav_body
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("未登录或 Cookie 已失效");
            return Err(format_bili_api_error("查询 B站登录账号失败", code, msg));
        }
        let data = nav_body.get("data").ok_or("nav 响应缺少 data")?;
        if data.get("isLogin").and_then(Value::as_bool) != Some(true) {
            return Err("B站账号未登录或登录已过期".to_string());
        }
        let uid = data
            .get("mid")
            .and_then(Value::as_u64)
            .filter(|&u| u > 0)
            .ok_or("未获取到 B站账号 UID")?;
        let name = data
            .get("uname")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| format!("UID {uid}"));

        let room_url = format!("https://api.live.bilibili.com/room/v1/Room/getRoomInfoOld?mid={uid}");
        let own_room_id = match self
            .http
            .get(&room_url)
            .header("Referer", "https://live.bilibili.com/")
            .header("Cookie", cookie)
            .send()
            .await
        {
            Ok(resp) => match read_json_response(resp, "查询名下直播间").await {
                Ok(room_body) => parse_own_room_id(&room_body),
                Err(_) => None,
            },
            Err(_) => None,
        };

        Ok(AccountProfile {
            uid,
            name,
            own_room_id,
        })
    }

    /// 若已配置 Cookie 但尚未拉取账号昵称与名下直播间，后台静默补全。
    pub async fn hydrate_account_profile(&self) {
        let cookie_opt = self.config().cookie;
        let Some(cookie) = cookie_opt.filter(|c| has_valid_sessdata(Some(c))) else {
            return;
        };
        if let Ok(profile) = self.fetch_account_profile(&cookie).await {
            let same_cookie = self.config().cookie.as_deref() == Some(cookie.as_str());
            if same_cookie {
                self.set_account_profile(profile);
            }
        }
    }

    pub fn state_snapshot(&self) -> BiliState {
        let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        let dpm = inner.danmaku_tracker.per_min(Instant::now());
        inner.state.danmaku_per_min = dpm;
        inner.state.dropped_count = inner.rate_limiter.dropped_count();
        inner.state.clone()
    }

    pub fn sync_bridge_state(&self) {
        let (sink, patch) = {
            let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
            let dpm = inner.danmaku_tracker.per_min(Instant::now());
            inner.state.danmaku_per_min = dpm;
            inner.state.dropped_count = inner.rate_limiter.dropped_count();
            (inner.sink.clone(), inner.state.to_bridge_json())
        };
        if let Some(sink) = sink {
            sink.patch_state(patch);
        }
    }

    pub fn recent(&self, kind: Option<&str>, limit: usize) -> Vec<FeedEntry> {
        let inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        let filter_kind = match kind.unwrap_or("all") {
            "danmaku" => Some(FeedKind::Danmaku),
            "superchat" => Some(FeedKind::Superchat),
            "gift" => Some(FeedKind::Gift),
            "guard" => Some(FeedKind::Guard),
            _ => None,
        };
        inner
            .recent_feed
            .iter()
            .filter(|e| filter_kind.is_none_or(|k| e.kind == k))
            .take(limit.clamp(1, 100))
            .cloned()
            .collect()
    }

    /// 首次启动时若配置了 `room_id`，在后台以指数退避重连自动接入直播间。
    pub fn maybe_auto_connect(&self) {
        let room_id = self
            .inner
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .config
            .room_id;
        let Some(rid) = room_id else {
            return;
        };
        let generation = {
            let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
            if inner.desired_room_id.is_some() {
                return;
            }
            inner.desired_room_id = Some(rid);
            inner.generation += 1;
            if let Some(old) = inner.worker.take() {
                old.abort();
            }
            inner.generation
        };
        let client = self.clone();
        let handle = tokio::spawn(async move {
            client.run_reconnect_loop(rid, generation, None).await;
        });
        let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        if inner.generation == generation {
            inner.worker = Some(handle);
        } else {
            handle.abort();
        }
    }

    /// 连接到指定直播间（同步完成初始握手后交由后台长连接任务维护）。
    pub async fn connect(&self, room_id_override: Option<u64>) -> Result<BiliState, String> {
        let target_room = room_id_override.or_else(|| self.config().room_id);
        let Some(rid) = target_room else {
            return Err("未指定直播间号：请传入 roomId 或在插件设置中填写直播间号".to_string());
        };

        let generation = {
            let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
            inner.desired_room_id = Some(rid);
            inner.generation += 1;
            if let Some(old) = inner.worker.take() {
                old.abort();
            }
            inner.state.last_error = None;
            inner.danmaku_tracker.clear();
            inner.recent_feed.clear();
            inner.generation
        };

        let established = match self.establish_connection(rid).await {
            Ok(conn) => conn,
            Err(err) => {
                {
                    let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
                    if inner.generation == generation {
                        inner.desired_room_id = None;
                        inner.state.connected = false;
                        inner.state.last_error = Some(err.clone());
                    }
                }
                self.sync_bridge_state();
                return Err(err);
            }
        };

        let client = self.clone();
        let handle = tokio::spawn(async move {
            client
                .run_reconnect_loop(rid, generation, Some(established))
                .await;
        });
        {
            let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
            if inner.generation == generation {
                inner.worker = Some(handle);
            } else {
                handle.abort();
            }
        }

        Ok(self.state_snapshot())
    }

    /// 主动断开直播间连接并停止自动重连。
    pub fn disconnect(&self) -> BiliState {
        let (flushed, sink, patch) = {
            let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
            inner.desired_room_id = None;
            inner.generation += 1;
            if let Some(old) = inner.worker.take() {
                old.abort();
            }
            let flushed = inner.gift_aggregator.flush_all();
            inner.state.connected = false;
            inner.state.last_error = None;
            inner.state.danmaku_per_min = 0;
            inner.danmaku_tracker.clear();
            let patch = inner.state.to_bridge_json();
            (flushed, inner.sink.clone(), patch)
        };
        for gift in flushed {
            self.record_gift_event(gift, Instant::now());
        }
        if let Some(sink) = sink {
            sink.patch_state(patch);
        }
        self.state_snapshot()
    }

    pub fn shutdown(&self) {
        self.cancel_login_task();
        let _ = self.disconnect();
    }

    /// 发送直播间弹幕（需要配置包含 `SESSDATA` 与 `bili_jct` 的 Cookie）。
    pub async fn send_danmaku(
        &self,
        text: &str,
        room_id_override: Option<u64>,
    ) -> Result<Value, String> {
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return Err("弹幕内容不能为空".to_string());
        }
        if trimmed.chars().count() > 40 {
            return Err("弹幕内容不能超过 40 个字".to_string());
        }

        let (cfg, state_room) = {
            let inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
            (inner.config.clone(), inner.state.room_id)
        };
        let room_id = room_id_override
            .or(state_room)
            .or(cfg.room_id)
            .ok_or_else(|| {
                "未指定直播间号：请先连接直播间或在参数/设置中填写直播间号".to_string()
            })?;

        let cookie = cfg.cookie.as_deref().map(str::trim).unwrap_or("");
        if cookie.is_empty() {
            return Err(
                "发送弹幕需要先在插件设置中填写包含 SESSDATA 与 bili_jct 的 B站账号 Cookie"
                    .to_string(),
            );
        }
        let sessdata = parse_cookie_field(cookie, "SESSDATA");
        let csrf = parse_cookie_field(cookie, "bili_jct");
        if sessdata.is_none() || csrf.is_none() {
            return Err(
                "Cookie 中缺少 SESSDATA 或 bili_jct 字段，请从浏览器复制完整的 B站 Cookie 后重试"
                    .to_string(),
            );
        }
        let csrf_token = csrf.unwrap_or_default();

        // 若是短号则尝试换取真实房间号
        let real_room_id = match self.fetch_room_info(room_id).await {
            Ok(info) => info.real_room_id,
            Err(_) => room_id,
        };

        let rnd = now_unix_secs().to_string();
        let room_str = real_room_id.to_string();
        let form = [
            ("bubble", "0"),
            ("msg", trimmed),
            ("color", "16777215"),
            ("mode", "1"),
            ("fontsize", "25"),
            ("rnd", rnd.as_str()),
            ("roomid", room_str.as_str()),
            ("csrf", csrf_token.as_str()),
            ("csrf_token", csrf_token.as_str()),
        ];

        let resp = self
            .http
            .post("https://api.live.bilibili.com/msg/send")
            .header("Cookie", cookie)
            .header(
                "Referer",
                format!("https://live.bilibili.com/{real_room_id}"),
            )
            .header("Origin", "https://live.bilibili.com")
            .form(&form)
            .send()
            .await
            .map_err(|e| format!("发送弹幕请求失败：{e}"))?;

        let body = read_json_response(resp, "发送弹幕").await?;
        let code = body.get("code").and_then(Value::as_i64).unwrap_or(-1);
        if code != 0 {
            let msg = body
                .get("message")
                .or_else(|| body.get("msg"))
                .and_then(Value::as_str)
                .unwrap_or("未知错误");
            return Err(format_bili_api_error("发送弹幕失败", code, msg));
        }

        Ok(json!({
            "sent": true,
            "roomId": real_room_id,
            "text": trimmed,
        }))
    }

    async fn fetch_room_info(&self, room_id: u64) -> Result<RoomInitInfo, String> {
        let url = format!("https://api.live.bilibili.com/room/v1/Room/get_info?room_id={room_id}");
        let resp = self
            .http
            .get(&url)
            .header("Referer", "https://live.bilibili.com/")
            .send()
            .await
            .map_err(|e| format!("获取直播间信息失败：{e}"))?;
        let body = read_json_response(resp, "获取直播间信息").await?;
        let code = body.get("code").and_then(Value::as_i64).unwrap_or(-1);
        if code != 0 {
            let msg = body
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("房间不存在或接口拒绝");
            return Err(format_bili_api_error(
                &format!("获取直播间 {room_id} 失败"),
                code,
                msg,
            ));
        }
        let data = body.get("data").ok_or("直播间响应缺少 data 字段")?;
        let real_room_id = data
            .get("room_id")
            .and_then(Value::as_u64)
            .unwrap_or(room_id);
        let live_code = data.get("live_status").and_then(Value::as_u64).unwrap_or(0);
        let title = data
            .get("title")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let popularity = data.get("online").and_then(Value::as_u64).unwrap_or(0);

        Ok(RoomInitInfo {
            real_room_id,
            live_status: live_status_str(live_code),
            title,
            popularity,
        })
    }

    async fn fetch_nav_wbi_and_uid(
        &self,
        cookie: Option<&str>,
    ) -> Result<(String, String, u64), String> {
        let mut req = self
            .http
            .get("https://api.bilibili.com/x/web-interface/nav")
            .header("Referer", "https://www.bilibili.com/");
        if let Some(c) = cookie.filter(|s| !s.trim().is_empty()) {
            req = req.header("Cookie", c);
        }
        let resp = req
            .send()
            .await
            .map_err(|e| format!("获取 WBI 签名信息失败：{e}"))?;
        let body = read_json_response(resp, "获取 WBI 签名信息").await?;
        if body.get("code").and_then(Value::as_i64) == Some(-352) {
            return Err(BILI_RISK_352_MSG.to_string());
        }
        let data = body.get("data").ok_or("nav 响应缺少 data")?;
        let img_url = data
            .pointer("/wbi_img/img_url")
            .and_then(Value::as_str)
            .ok_or("nav 响应缺少 wbi_img.img_url")?;
        let sub_url = data
            .pointer("/wbi_img/sub_url")
            .and_then(Value::as_str)
            .ok_or("nav 响应缺少 wbi_img.sub_url")?;
        let img_key = extract_key_stem(img_url).ok_or("无法提取 WBI img_key")?;
        let sub_key = extract_key_stem(sub_url).ok_or("无法提取 WBI sub_key")?;
        let uid = data.get("mid").and_then(Value::as_u64).unwrap_or(0);
        Ok((img_key, sub_key, uid))
    }

    async fn fetch_buvid3(&self) -> Option<String> {
        let resp = self
            .http
            .get("https://api.bilibili.com/x/frontend/finger/spi")
            .header("Referer", "https://www.bilibili.com/")
            .send()
            .await
            .ok()?;
        if !resp.status().is_success() {
            return None;
        }
        let raw = resp.text().await.ok()?;
        let body: Value = serde_json::from_str(&raw).ok()?;
        body.pointer("/data/b_3")
            .and_then(Value::as_str)
            .map(str::to_string)
    }

    async fn fetch_danmu_info(&self, real_room_id: u64) -> Result<DanmuServerInfo, String> {
        let cookie_opt = self.config().cookie;
        let (img_key, sub_key, uid) = self.fetch_nav_wbi_and_uid(cookie_opt.as_deref()).await?;

        let mut buvid = cookie_opt
            .as_deref()
            .and_then(|c| parse_cookie_field(c, "buvid3"));
        if buvid.is_none() {
            buvid = self.fetch_buvid3().await;
        }
        let effective_cookie = merge_cookie_with_buvid3(cookie_opt.as_deref(), buvid.as_deref());

        let room_str = real_room_id.to_string();
        let (_, signed_query) = sign_wbi(
            &[("id", room_str.as_str()), ("type", "0")],
            &img_key,
            &sub_key,
            now_unix_secs(),
        );
        let url = format!(
            "https://api.live.bilibili.com/xlive/web-room/v1/index/getDanmuInfo?{signed_query}"
        );
        let mut req = self
            .http
            .get(&url)
            .header(
                "Referer",
                format!("https://live.bilibili.com/{real_room_id}"),
            )
            .header("Origin", "https://live.bilibili.com");
        if let Some(c) = effective_cookie.as_deref() {
            req = req.header("Cookie", c);
        }
        let resp = req
            .send()
            .await
            .map_err(|e| format!("获取弹幕服务器地址失败：{e}"))?;
        let body = read_json_response(resp, "获取弹幕服务器").await?;
        let code = body.get("code").and_then(Value::as_i64).unwrap_or(-1);
        if code != 0 {
            let msg = body
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("getDanmuInfo 错误");
            return Err(format_bili_api_error("获取弹幕服务器失败", code, msg));
        }

        let data = body.get("data").ok_or("getDanmuInfo 缺少 data")?;
        let token = data
            .get("token")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let mut ws_urls = Vec::new();
        if let Some(hosts) = data.get("host_list").and_then(Value::as_array) {
            for h in hosts {
                if let Some(host) = h.get("host").and_then(Value::as_str) {
                    let port = h.get("wss_port").and_then(Value::as_u64).unwrap_or(443);
                    ws_urls.push(format!("wss://{host}:{port}/sub"));
                }
            }
        }
        if ws_urls.is_empty() {
            ws_urls.push("wss://broadcastlv.chat.bilibili.com:443/sub".to_string());
        }

        Ok(DanmuServerInfo {
            token,
            ws_urls,
            uid,
            buvid,
        })
    }

    async fn establish_connection(&self, room_id: u64) -> Result<WsStream, String> {
        let info = self.fetch_room_info(room_id).await?;
        let danmu = self.fetch_danmu_info(info.real_room_id).await?;

        let mut last_err = None;
        for ws_url in &danmu.ws_urls {
            let mut request = match ws_url.into_client_request() {
                Ok(r) => r,
                Err(e) => {
                    last_err = Some(format!("WebSocket 地址无效 {ws_url}：{e}"));
                    continue;
                }
            };
            if let Ok(ua) = USER_AGENT.parse() {
                request.headers_mut().insert("User-Agent", ua);
            }
            if let Ok(origin) = "https://live.bilibili.com".parse() {
                request.headers_mut().insert("Origin", origin);
            }

            let connect_res = tokio::time::timeout(
                Duration::from_secs(10),
                tokio_tungstenite::connect_async(request),
            )
            .await;

            let (mut ws, _) = match connect_res {
                Ok(Ok(pair)) => pair,
                Ok(Err(e)) => {
                    last_err = Some(format!("连接 {ws_url} 失败：{e}"));
                    continue;
                }
                Err(_) => {
                    last_err = Some(format!("连接 {ws_url} 超时"));
                    continue;
                }
            };

            let auth_pkt = encode_auth(
                danmu.uid,
                info.real_room_id,
                &danmu.token,
                danmu.buvid.as_deref(),
            );
            if let Err(e) = ws.send(Message::Binary(auth_pkt.into())).await {
                last_err = Some(format!("发送进房认证包失败：{e}"));
                continue;
            }

            let hb_pkt = encode_heartbeat(1);
            let _ = ws.send(Message::Binary(hb_pkt.into())).await;

            let live_changed = {
                let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
                let prev_status = inner.state.live_status.clone();
                let prev_title = inner.state.title.clone();
                let had_room = inner.state.room_id == Some(info.real_room_id);
                inner.state.connected = true;
                inner.state.room_id = Some(info.real_room_id);
                inner.state.live_status = info.live_status.clone();
                inner.state.title = Some(info.title.clone());
                inner.state.popularity = info.popularity;
                inner.state.last_error = None;
                had_room
                    && (prev_status != info.live_status
                        || prev_title.as_deref() != Some(info.title.as_str()))
            };
            self.sync_bridge_state();
            if live_changed {
                self.emit_live_changed(&info.live_status, &info.title);
            }
            return Ok(ws);
        }

        Err(last_err.unwrap_or_else(|| "无法连接到任何 B站弹幕服务器".to_string()))
    }

    async fn run_reconnect_loop(&self, room_id: u64, generation: u64, initial: Option<WsStream>) {
        let mut backoff = BACKOFF_MIN;
        let mut pending_ws = initial;

        loop {
            if !self.is_generation_active(generation) {
                break;
            }

            let ws = match pending_ws.take() {
                Some(s) => s,
                None => match self.establish_connection(room_id).await {
                    Ok(s) => s,
                    Err(err) => {
                        {
                            let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
                            if inner.generation != generation {
                                break;
                            }
                            inner.state.connected = false;
                            inner.state.last_error = Some(err);
                        }
                        self.sync_bridge_state();
                        tokio::time::sleep(backoff).await;
                        backoff = (backoff * 2).min(BACKOFF_MAX);
                        continue;
                    }
                },
            };

            backoff = BACKOFF_MIN;
            let _ = self.pump_ws(ws, generation).await;

            if !self.is_generation_active(generation) {
                break;
            }

            {
                let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
                inner.state.connected = false;
                inner.state.last_error = Some("弹幕连接已断开，正在重连…".to_string());
            }
            self.sync_bridge_state();
            tokio::time::sleep(backoff).await;
            backoff = (backoff * 2).min(BACKOFF_MAX);
        }
    }

    fn is_generation_active(&self, generation: u64) -> bool {
        let inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        inner.generation == generation && inner.desired_room_id.is_some()
    }

    async fn pump_ws(&self, mut ws: WsStream, generation: u64) -> Result<(), String> {
        let mut hb_interval = tokio::time::interval(HEARTBEAT_INTERVAL);
        hb_interval.tick().await;
        let mut flush_interval = tokio::time::interval(COMBO_FLUSH_INTERVAL);
        flush_interval.tick().await;
        let mut seq: u32 = 2;

        loop {
            if !self.is_generation_active(generation) {
                let _ = ws.close(None).await;
                return Ok(());
            }

            tokio::select! {
                _ = hb_interval.tick() => {
                    let pkt = encode_heartbeat(seq);
                    seq = seq.wrapping_add(1);
                    if let Err(e) = ws.send(Message::Binary(pkt.into())).await {
                        return Err(format!("发送心跳失败：{e}"));
                    }
                }
                _ = flush_interval.tick() => {
                    self.flush_ready_gifts(Instant::now());
                }
                msg = ws.next() => {
                    match msg {
                        Some(Ok(Message::Binary(bytes))) => {
                            if let Ok(frames) = decode_frames(&bytes) {
                                self.handle_frames(frames);
                            }
                        }
                        Some(Ok(Message::Ping(payload))) => {
                            let _ = ws.send(Message::Pong(payload)).await;
                        }
                        Some(Ok(Message::Close(_))) | None => {
                            return Err("服务端关闭了连接".to_string());
                        }
                        Some(Err(e)) => {
                            return Err(format!("WebSocket 接收失败：{e}"));
                        }
                        _ => {}
                    }
                }
            }
        }
    }

    fn handle_frames(&self, frames: Vec<DecodedFrame>) {
        let mut pop_changed = false;
        for frame in frames {
            match frame {
                DecodedFrame::AuthReply(_) => {}
                DecodedFrame::Popularity(pop) => {
                    let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
                    inner.state.popularity = pop as u64;
                    pop_changed = true;
                }
                DecodedFrame::Command(val) => {
                    if let Some(cmd) = parse_command(&val) {
                        self.handle_live_command(cmd, Instant::now());
                    }
                }
            }
        }
        if pop_changed {
            self.sync_bridge_state();
        }
    }

    /// 处理单条解析后的直播间命令（含过滤、连击聚合、限流与事件发射）。
    pub fn handle_live_command(&self, cmd: LiveCommand, now: Instant) {
        match cmd {
            LiveCommand::Danmaku {
                user,
                text,
                medal,
                guard_level,
            } => {
                let (sink, emitted, state_patch) = {
                    let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
                    if inner.banned_filter.is_blocked(&text) {
                        return;
                    }
                    inner.danmaku_tracker.record(now);
                    inner.state.danmaku_per_min = inner.danmaku_tracker.per_min(now);

                    let allowed = inner.rate_limiter.try_acquire(now);
                    inner.state.dropped_count = inner.rate_limiter.dropped_count();
                    if !allowed {
                        (inner.sink.clone(), None, Some(inner.state.to_bridge_json()))
                    } else {
                        push_recent(
                            &mut inner.recent_feed,
                            FeedEntry {
                                kind: FeedKind::Danmaku,
                                timestamp_ms: now_unix_ms(),
                                user: user.clone(),
                                text: Some(text.clone()),
                                medal: medal.clone(),
                                guard_level: Some(guard_level),
                                price_cny: None,
                                gift_name: None,
                                count: None,
                                total_value_cny: None,
                                guard_name: None,
                            },
                        );
                        (
                            inner.sink.clone(),
                            Some(json!({
                                "user": user,
                                "text": text,
                                "medal": medal,
                                "guardLevel": guard_level,
                            })),
                            Some(inner.state.to_bridge_json()),
                        )
                    }
                };
                if let Some(sink) = sink {
                    if let Some(data) = emitted {
                        sink.emit_event("bilibili-live.danmaku", data);
                    }
                    if let Some(patch) = state_patch {
                        sink.patch_state(patch);
                    }
                }
            }
            LiveCommand::SuperChat {
                user,
                text,
                price_cny,
            } => {
                let (sink, allowed) = {
                    let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
                    let allowed = inner.rate_limiter.try_acquire(now);
                    inner.state.dropped_count = inner.rate_limiter.dropped_count();
                    if allowed {
                        push_recent(
                            &mut inner.recent_feed,
                            FeedEntry {
                                kind: FeedKind::Superchat,
                                timestamp_ms: now_unix_ms(),
                                user: user.clone(),
                                text: Some(text.clone()),
                                medal: None,
                                guard_level: None,
                                price_cny: Some(price_cny),
                                gift_name: None,
                                count: None,
                                total_value_cny: None,
                                guard_name: None,
                            },
                        );
                    }
                    (inner.sink.clone(), allowed)
                };
                if let Some(sink) = sink {
                    if allowed {
                        sink.emit_event(
                            "bilibili-live.superchat",
                            json!({
                                "user": user,
                                "text": text,
                                "priceCny": price_cny,
                            }),
                        );
                    } else {
                        self.sync_bridge_state();
                    }
                }
            }
            LiveCommand::Gift {
                user,
                gift_name,
                count,
                total_value_cny,
            } => {
                let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
                inner
                    .gift_aggregator
                    .push(user, gift_name, count, total_value_cny, now);
            }
            LiveCommand::Guard {
                user,
                guard_level,
                guard_name,
                count,
            } => {
                let (sink, allowed) = {
                    let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
                    let allowed = inner.rate_limiter.try_acquire(now);
                    inner.state.dropped_count = inner.rate_limiter.dropped_count();
                    if allowed {
                        push_recent(
                            &mut inner.recent_feed,
                            FeedEntry {
                                kind: FeedKind::Guard,
                                timestamp_ms: now_unix_ms(),
                                user: user.clone(),
                                text: None,
                                medal: None,
                                guard_level: Some(guard_level),
                                price_cny: None,
                                gift_name: None,
                                count: Some(count),
                                total_value_cny: None,
                                guard_name: Some(guard_name.clone()),
                            },
                        );
                    }
                    (inner.sink.clone(), allowed)
                };
                if let Some(sink) = sink {
                    if allowed {
                        sink.emit_event(
                            "bilibili-live.guard",
                            json!({
                                "user": user,
                                "guardLevel": guard_level,
                                "guardName": guard_name,
                                "count": count,
                            }),
                        );
                    } else {
                        self.sync_bridge_state();
                    }
                }
            }
            LiveCommand::LiveStarted => {
                let (changed, title) = {
                    let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
                    let changed = inner.state.live_status != "LIVE";
                    inner.state.live_status = "LIVE".to_string();
                    (changed, inner.state.title.clone().unwrap_or_default())
                };
                if changed {
                    self.sync_bridge_state();
                    self.emit_live_changed("LIVE", &title);
                }
            }
            LiveCommand::Preparing => {
                let (changed, title) = {
                    let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
                    let changed = inner.state.live_status != "PREPARING";
                    inner.state.live_status = "PREPARING".to_string();
                    (changed, inner.state.title.clone().unwrap_or_default())
                };
                if changed {
                    self.sync_bridge_state();
                    self.emit_live_changed("PREPARING", &title);
                }
            }
            LiveCommand::RoomChange { title } => {
                let (changed, status) = {
                    let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
                    let changed = inner.state.title.as_deref() != Some(title.as_str());
                    inner.state.title = Some(title.clone());
                    (changed, inner.state.live_status.clone())
                };
                if changed {
                    self.sync_bridge_state();
                    self.emit_live_changed(&status, &title);
                }
            }
        }
    }

    pub fn flush_ready_gifts(&self, now: Instant) {
        let ready = {
            let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
            inner.gift_aggregator.drain_ready(now)
        };
        for gift in ready {
            self.record_gift_event(gift, now);
        }
    }

    fn record_gift_event(&self, gift: crate::filter::AggregatedGift, now: Instant) {
        let (sink, allowed) = {
            let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
            let allowed = inner.rate_limiter.try_acquire(now);
            inner.state.dropped_count = inner.rate_limiter.dropped_count();
            if allowed {
                push_recent(
                    &mut inner.recent_feed,
                    FeedEntry {
                        kind: FeedKind::Gift,
                        timestamp_ms: now_unix_ms(),
                        user: gift.user.clone(),
                        text: None,
                        medal: None,
                        guard_level: None,
                        price_cny: None,
                        gift_name: Some(gift.gift_name.clone()),
                        count: Some(gift.count),
                        total_value_cny: Some(gift.total_value_cny),
                        guard_name: None,
                    },
                );
            }
            (inner.sink.clone(), allowed)
        };
        if let Some(sink) = sink {
            if allowed {
                sink.emit_event(
                    "bilibili-live.gift",
                    json!({
                        "user": gift.user,
                        "giftName": gift.gift_name,
                        "count": gift.count,
                        "totalValueCny": gift.total_value_cny,
                    }),
                );
            } else {
                self.sync_bridge_state();
            }
        }
    }

    fn emit_live_changed(&self, live_status: &str, title: &str) {
        let sink = self
            .inner
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .sink
            .clone();
        if let Some(sink) = sink {
            sink.emit_event(
                "bilibili-live.live_changed",
                json!({
                    "liveStatus": live_status,
                    "title": title,
                }),
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct MockSink {
        events: Mutex<Vec<(String, Value)>>,
        patches: Mutex<Vec<Value>>,
    }

    impl MockSink {
        fn new() -> Self {
            Self {
                events: Mutex::new(Vec::new()),
                patches: Mutex::new(Vec::new()),
            }
        }
    }

    impl BridgeSink for MockSink {
        fn patch_state(&self, patch: Value) {
            self.patches.lock().unwrap().push(patch);
        }

        fn emit_event(&self, event: &str, data: Value) {
            self.events.lock().unwrap().push((event.to_string(), data));
        }
    }

    #[test]
    fn client_filters_banned_words_limits_rate_and_aggregates_gifts() {
        let cfg = BiliConfig {
            rate_limit_per_sec: 2,
            banned_words: "违禁词".to_string(),
            ..BiliConfig::default()
        };
        let client = BiliClient::new(cfg);
        let sink = Arc::new(MockSink::new());
        client.set_sink(sink.clone());

        let t0 = Instant::now();
        // 1. Banned word dropped silently before rate limiter
        client.handle_live_command(
            LiveCommand::Danmaku {
                user: "U1".into(),
                text: "这是违禁词哦".into(),
                medal: None,
                guard_level: 0,
            },
            t0,
        );
        assert_eq!(client.recent(None, 10).len(), 0);
        assert_eq!(client.state_snapshot().dropped_count, 0);

        // 2. Two valid danmaku pass, third is rate-limited & increments droppedCount
        for i in 0..3 {
            client.handle_live_command(
                LiveCommand::Danmaku {
                    user: format!("U{i}"),
                    text: format!("正常弹幕 {i}"),
                    medal: None,
                    guard_level: 0,
                },
                t0 + Duration::from_millis(i * 100),
            );
        }
        assert_eq!(client.recent(Some("danmaku"), 10).len(), 2);
        assert_eq!(client.state_snapshot().dropped_count, 1);

        // 3. Rapid gifts aggregate across 1.5s window and flush after window
        let t_gift = t0 + Duration::from_secs(2);
        client.handle_live_command(
            LiveCommand::Gift {
                user: "老板".into(),
                gift_name: "小心心".into(),
                count: 2,
                total_value_cny: 0.2,
            },
            t_gift,
        );
        client.handle_live_command(
            LiveCommand::Gift {
                user: "老板".into(),
                gift_name: "小心心".into(),
                count: 3,
                total_value_cny: 0.3,
            },
            t_gift + Duration::from_millis(400),
        );
        client.flush_ready_gifts(t_gift + Duration::from_millis(2000));

        let gifts = client.recent(Some("gift"), 10);
        assert_eq!(gifts.len(), 1);
        assert_eq!(gifts[0].count, Some(5));

        let events = sink.events.lock().unwrap();
        assert!(events.iter().any(|(e, _)| e == "bilibili-live.gift"));
    }

    #[test]
    fn formats_http_404_and_non_json_snippet_errors() {
        let err_404 = parse_http_json_response(
            "获取弹幕服务器",
            reqwest::StatusCode::NOT_FOUND,
            "<html><body>404 Not Found</body></html>",
        )
        .unwrap_err();
        assert!(err_404.contains("HTTP 404"), "got: {err_404}");
        assert!(err_404.contains("404 Not Found"), "got: {err_404}");

        let long_html = format!("<html>{}</html>", "x".repeat(300));
        let err_non_json = parse_http_json_response(
            "获取弹幕服务器",
            reqwest::StatusCode::OK,
            &long_html,
        )
        .unwrap_err();
        assert!(err_non_json.contains("HTTP 200"), "got: {err_non_json}");
        assert!(err_non_json.contains("…"), "expected truncation: {err_non_json}");
        assert!(err_non_json.contains("<html>"), "got: {err_non_json}");
    }

    #[test]
    fn formats_352_risk_error_and_merges_buvid3_cookie() {
        let err_352 = format_bili_api_error("获取弹幕服务器失败", -352, "风控拦截");
        assert!(err_352.contains("-352"), "got: {err_352}");
        assert!(err_352.contains("插件设置"), "got: {err_352}");
        assert!(err_352.contains("Cookie"), "got: {err_352}");

        let other = format_bili_api_error("获取弹幕服务器失败", -400, "参数错误");
        assert_eq!(other, "获取弹幕服务器失败（code=-400）：参数错误");

        assert_eq!(
            merge_cookie_with_buvid3(None, Some("B3-VAL")).as_deref(),
            Some("buvid3=B3-VAL")
        );
        assert_eq!(
            merge_cookie_with_buvid3(Some("SESSDATA=abc; bili_jct=xyz;"), Some("B3-VAL"))
                .as_deref(),
            Some("SESSDATA=abc; bili_jct=xyz; buvid3=B3-VAL")
        );
        assert_eq!(
            merge_cookie_with_buvid3(Some("SESSDATA=abc; buvid3=KEEP"), Some("B3-NEW"))
                .as_deref(),
            Some("SESSDATA=abc; buvid3=KEEP")
        );
    }
}
