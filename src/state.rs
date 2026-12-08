//! B站直播副驾插件配置与共享状态模型。

use std::collections::VecDeque;

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

pub const DEFAULT_RATE_LIMIT_PER_SEC: u32 = 15;
pub const MAX_KOTONE_EVENTS_PER_SEC: u32 = 20;
pub const MAX_RECENT_FEED: usize = 200;

/// 插件设置（对应 `plugin.toml` 的 `[settings]`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BiliConfig {
    pub room_id: Option<u64>,
    pub cookie: Option<String>,
    pub open_app_id: Option<String>,
    pub open_code: Option<String>,
    pub rate_limit_per_sec: u32,
    pub banned_words: String,
}

impl Default for BiliConfig {
    fn default() -> Self {
        Self {
            room_id: None,
            cookie: None,
            open_app_id: None,
            open_code: None,
            rate_limit_per_sec: DEFAULT_RATE_LIMIT_PER_SEC,
            banned_words: String::new(),
        }
    }
}

/// 解析数字、数字字符串或 `live.bilibili.com` 直播间网址中的房间号。
pub fn parse_room_id_input(v: &Value) -> Result<Option<u64>, String> {
    if v.is_null() {
        return Ok(None);
    }
    if let Some(n) = v.as_u64() {
        return if n > 0 {
            Ok(Some(n))
        } else {
            Err("直播间号必须是大于 0 的正整数".to_string())
        };
    }
    if v.is_number() {
        return Err("直播间号格式不正确，请传入正整数或 B站直播间网址".to_string());
    }
    if let Some(s) = v.as_str() {
        let trimmed = s.trim();
        if trimmed.is_empty() {
            return Ok(None);
        }
        if trimmed.chars().all(|c| c.is_ascii_digit()) {
            return match trimmed.parse::<u64>() {
                Ok(n) if n > 0 => Ok(Some(n)),
                _ => Err("直播间号必须是大于 0 的数字".to_string()),
            };
        }
        let base = trimmed
            .split(['?', '#'])
            .next()
            .unwrap_or(trimmed)
            .trim_end_matches('/');
        if base.contains("live.bilibili.com/") {
            if let Some(seg) = base.rsplit('/').next() {
                if !seg.is_empty() && seg.chars().all(|c| c.is_ascii_digit()) {
                    if let Ok(n) = seg.parse::<u64>() {
                        if n > 0 {
                            return Ok(Some(n));
                        }
                    }
                }
            }
        }
        return Err(
            "参数 roomId 格式不正确，请传入直播间号（如 4105503）或 B站直播间网址".to_string(),
        );
    }
    Err("参数 roomId 格式不正确，请传入数字、数字字符串或 B站直播间网址".to_string())
}

impl BiliConfig {
    /// 从环境变量读取默认设置（脱离 Kotone 单独跑 MCP 时使用）。
    pub fn from_env() -> Self {
        let mut cfg = Self::default();
        if let Ok(room) = std::env::var("BILI_ROOM_ID") {
            if let Ok(Some(n)) = parse_room_id_input(&Value::String(room)) {
                cfg.room_id = Some(n);
            }
        }
        if let Ok(cookie) = std::env::var("BILI_COOKIE") {
            let trimmed = cookie.trim();
            if !trimmed.is_empty() {
                cfg.cookie = Some(trimmed.to_string());
            }
        }
        if let Ok(app_id) = std::env::var("BILI_OPEN_APP_ID") {
            let trimmed = app_id.trim();
            if !trimmed.is_empty() {
                cfg.open_app_id = Some(trimmed.to_string());
            }
        }
        if let Ok(code) = std::env::var("BILI_OPEN_CODE") {
            let trimmed = code.trim();
            if !trimmed.is_empty() {
                cfg.open_code = Some(trimmed.to_string());
            }
        }
        if let Ok(limit) = std::env::var("BILI_RATE_LIMIT_PER_SEC") {
            if let Ok(n) = limit.trim().parse::<u32>() {
                cfg.rate_limit_per_sec = n.clamp(1, MAX_KOTONE_EVENTS_PER_SEC);
            }
        }
        if let Ok(words) = std::env::var("BILI_BANNED_WORDS") {
            cfg.banned_words = words;
        }
        cfg
    }

    /// 合并 Kotone `kotone/settings.get` 的值与系统密码库中的 `cookie` / `open_code`。
    pub fn apply_kotone_settings(
        &mut self,
        values: &Map<String, Value>,
        cookie: Option<String>,
        open_code: Option<String>,
    ) {
        if let Some(v) = values.get("room_id") {
            self.room_id = parse_room_id_input(v).ok().flatten();
        }
        if let Some(v) = values.get("open_app_id").and_then(Value::as_str) {
            let trimmed = v.trim();
            self.open_app_id = (!trimmed.is_empty()).then(|| trimmed.to_string());
        }
        if let Some(limit) = values.get("rate_limit_per_sec").and_then(Value::as_f64) {
            let n = limit.round() as i64;
            self.rate_limit_per_sec = n.clamp(1, MAX_KOTONE_EVENTS_PER_SEC as i64) as u32;
        }
        if let Some(words) = values.get("banned_words").and_then(Value::as_str) {
            self.banned_words = words.to_string();
        }
        if cookie.is_some() {
            self.cookie = cookie.filter(|s| !s.trim().is_empty());
        }
        if open_code.is_some() {
            self.open_code = open_code.filter(|s| !s.trim().is_empty());
        }
    }
}

/// 已登录的 B站账号及本人直播间信息。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AccountProfile {
    pub uid: u64,
    pub name: String,
    pub own_room_id: Option<u64>,
}

/// 从 `room/v1/Room/getRoomInfoOld` 响应中解析主播本人直播间号（仅在已开通直播间时返回 `Some`）。
pub fn parse_own_room_id(body: &Value) -> Option<u64> {
    if body.get("code").and_then(Value::as_i64) != Some(0) {
        return None;
    }
    let data = body.get("data")?;
    if data.get("roomStatus").and_then(Value::as_u64) != Some(1) {
        return None;
    }
    data.get("roomid").and_then(Value::as_u64).filter(|&id| id > 0)
}

/// 从 WebView 返回的 `(name, value)` 列表中提取发送弹幕与连接直播所需的标准 Cookie 串；缺少 `SESSDATA` 时返回 `None`。
pub fn build_cookie_header_from_pairs(cookies: &[(String, String)]) -> Option<String> {
    const KEYS: [&str; 7] = [
        "SESSDATA",
        "bili_jct",
        "DedeUserID",
        "DedeUserID__ckMd5",
        "buvid3",
        "buvid4",
        "sid",
    ];
    let mut parts = Vec::new();
    let mut has_sessdata = false;
    for key in KEYS {
        if let Some((_, val)) = cookies
            .iter()
            .rev()
            .find(|(name, value)| name.trim() == key && !value.trim().is_empty())
        {
            if key == "SESSDATA" {
                has_sessdata = true;
            }
            parts.push(format!("{key}={}", val.trim()));
        }
    }
    if !has_sessdata {
        return None;
    }
    Some(parts.join("; "))
}

/// 从 B站 Cookie 字符串中提取指定键值（例如 `SESSDATA`、`bili_jct`、`buvid3`）。
pub fn parse_cookie_field(cookie: &str, name: &str) -> Option<String> {
    for part in cookie.split(';') {
        let trimmed = part.trim();
        if let Some((k, v)) = trimmed.split_once('=') {
            if k.trim() == name {
                let val = v.trim();
                if !val.is_empty() {
                    return Some(val.to_string());
                }
            }
        }
    }
    None
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum FeedKind {
    Danmaku,
    Superchat,
    Gift,
    Guard,
}

impl FeedKind {
    pub fn as_str(self) -> &'static str {
        match self {
            FeedKind::Danmaku => "danmaku",
            FeedKind::Superchat => "superchat",
            FeedKind::Gift => "gift",
            FeedKind::Guard => "guard",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FeedEntry {
    pub kind: FeedKind,
    pub timestamp_ms: u64,
    pub user: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub medal: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub guard_level: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub price_cny: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gift_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub count: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total_value_cny: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub guard_name: Option<String>,
}

/// 直播间实时状态快照。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BiliState {
    pub connected: bool,
    pub room_id: Option<u64>,
    pub live_status: String,
    pub title: Option<String>,
    pub popularity: u64,
    pub danmaku_per_min: u64,
    pub dropped_count: u64,
    pub last_error: Option<String>,
    pub logged_in: bool,
    pub login_stage: String,
    pub login_message: Option<String>,
    pub account_name: Option<String>,
    pub account_uid: Option<u64>,
    pub own_room_id: Option<u64>,
}

impl Default for BiliState {
    fn default() -> Self {
        Self {
            connected: false,
            room_id: None,
            live_status: "PREPARING".to_string(),
            title: None,
            popularity: 0,
            danmaku_per_min: 0,
            dropped_count: 0,
            last_error: None,
            logged_in: false,
            login_stage: "idle".to_string(),
            login_message: None,
            account_name: None,
            account_uid: None,
            own_room_id: None,
        }
    }
}

impl BiliState {
    /// 导出严格符合 `plugin.toml` `[state]` Schema 的 JSON 对象。
    pub fn to_bridge_json(&self) -> Value {
        json!({
            "connected": self.connected,
            "roomId": self.room_id,
            "liveStatus": self.live_status,
            "title": self.title,
            "popularity": self.popularity,
            "danmakuPerMin": self.danmaku_per_min,
            "droppedCount": self.dropped_count,
        })
    }

    /// 导出给 `bilibili-live.status` 与 MCP App 页面的完整状态（含 `lastError` 与账号登录状态）。
    pub fn to_status_json(&self) -> Value {
        json!({
            "connected": self.connected,
            "roomId": self.room_id,
            "liveStatus": self.live_status,
            "title": self.title,
            "popularity": self.popularity,
            "danmakuPerMin": self.danmaku_per_min,
            "droppedCount": self.dropped_count,
            "lastError": self.last_error,
            "loggedIn": self.logged_in,
            "loginStage": self.login_stage,
            "loginMessage": self.login_message,
            "accountName": self.account_name,
            "accountUid": self.account_uid,
            "ownRoomId": self.own_room_id,
        })
    }
}

pub fn push_recent(buf: &mut VecDeque<FeedEntry>, entry: FeedEntry) {
    buf.push_front(entry);
    while buf.len() > MAX_RECENT_FEED {
        buf.pop_back();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_cookie_fields_safely() {
        let cookie = "buvid3=ABC-123; SESSDATA=sess_val%2C1; bili_jct=csrf_token_xyz";
        assert_eq!(
            parse_cookie_field(cookie, "SESSDATA").as_deref(),
            Some("sess_val%2C1")
        );
        assert_eq!(
            parse_cookie_field(cookie, "bili_jct").as_deref(),
            Some("csrf_token_xyz")
        );
        assert_eq!(
            parse_cookie_field(cookie, "buvid3").as_deref(),
            Some("ABC-123")
        );
        assert_eq!(parse_cookie_field(cookie, "missing"), None);
    }

    #[test]
    fn applies_kotone_settings_and_clamps_rate_limit() {
        let mut cfg = BiliConfig::default();
        let vals: Map<String, Value> = serde_json::from_value(json!({
            "room_id": "22637261",
            "open_app_id": "123456",
            "rate_limit_per_sec": 99,
            "banned_words": "刷屏,广告"
        }))
        .unwrap();
        cfg.apply_kotone_settings(&vals, Some("SESSDATA=x; bili_jct=y".into()), None);
        assert_eq!(cfg.room_id, Some(22637261));
        assert_eq!(cfg.open_app_id.as_deref(), Some("123456"));
        assert_eq!(cfg.rate_limit_per_sec, 20);
        assert_eq!(cfg.banned_words, "刷屏,广告");
        assert_eq!(cfg.cookie.as_deref(), Some("SESSDATA=x; bili_jct=y"));
    }

    #[test]
    fn parses_flexible_room_id_inputs() {
        assert_eq!(parse_room_id_input(&json!(null)), Ok(None));
        assert_eq!(parse_room_id_input(&json!("")), Ok(None));
        assert_eq!(parse_room_id_input(&json!("  ")), Ok(None));
        assert_eq!(parse_room_id_input(&json!(6)), Ok(Some(6)));
        assert_eq!(parse_room_id_input(&json!("21645318")), Ok(Some(21645318)));
        assert_eq!(parse_room_id_input(&json!(" 6 ")), Ok(Some(6)));
        assert_eq!(
            parse_room_id_input(&json!("https://live.bilibili.com/21645318?live_from=71001")),
            Ok(Some(21645318))
        );
        assert_eq!(
            parse_room_id_input(&json!("http://live.bilibili.com/6/#top")),
            Ok(Some(6))
        );
        assert_eq!(
            parse_room_id_input(&json!("live.bilibili.com/blanc/21645318?liteVersion=true")),
            Ok(Some(21645318))
        );
        assert!(parse_room_id_input(&json!(0)).is_err());
        assert!(parse_room_id_input(&json!("0")).is_err());
        assert!(parse_room_id_input(&json!(-1)).is_err());
        assert!(parse_room_id_input(&json!("not-a-room")).is_err());
        assert!(parse_room_id_input(&json!("https://live.bilibili.com/")).is_err());

        let mut cfg = BiliConfig::default();
        let vals: Map<String, Value> = serde_json::from_value(json!({
            "room_id": "https://live.bilibili.com/21645318?live_from=1"
        }))
        .unwrap();
        cfg.apply_kotone_settings(&vals, None, None);
        assert_eq!(cfg.room_id, Some(21645318));
    }

    #[test]
    fn builds_cookie_header_and_parses_own_room_id() {
        let missing_sess = vec![
            ("bili_jct".to_string(), "csrf1".to_string()),
            ("buvid3".to_string(), "buv1".to_string()),
        ];
        assert_eq!(build_cookie_header_from_pairs(&missing_sess), None);

        let pairs = vec![
            ("unrelated".to_string(), "ignored".to_string()),
            ("SESSDATA".to_string(), "old_sess".to_string()),
            ("SESSDATA".to_string(), "real_sess%2C1".to_string()),
            ("bili_jct".to_string(), "csrf_tok".to_string()),
            ("buvid3".to_string(), "buvid_3".to_string()),
            ("DedeUserID".to_string(), "123456".to_string()),
        ];
        let header = build_cookie_header_from_pairs(&pairs).unwrap();
        assert_eq!(
            header,
            "SESSDATA=real_sess%2C1; bili_jct=csrf_tok; DedeUserID=123456; buvid3=buvid_3"
        );

        let live_own = json!({
            "code": 0,
            "data": { "roomStatus": 1, "roomid": 4105503 }
        });
        assert_eq!(parse_own_room_id(&live_own), Some(4105503));

        let no_room = json!({
            "code": 0,
            "data": { "roomStatus": 0, "roomid": 0 }
        });
        assert_eq!(parse_own_room_id(&no_room), None);
        assert_eq!(parse_own_room_id(&json!({ "code": -101 })), None);
    }
}
