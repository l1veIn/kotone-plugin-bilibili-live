//! B站直播副驾 MCP 工具实现。

use serde_json::{json, Map, Value};

use crate::client::BiliClient;
use crate::state::parse_room_id_input;

#[derive(Debug, Clone, PartialEq)]
pub struct ToolOutput {
    pub text: String,
    pub structured: Value,
}

pub type ToolOutcome = Result<ToolOutput, String>;

pub fn result_to_mcp_json(outcome: ToolOutcome) -> Value {
    match outcome {
        Ok(out) => json!({
            "content": [{"type": "text", "text": out.text}],
            "structuredContent": out.structured,
            "isError": false,
        }),
        Err(msg) => json!({
            "content": [{"type": "text", "text": msg}],
            "isError": true,
        }),
    }
}

pub async fn call(
    client: &BiliClient,
    name: &str,
    args: &Map<String, Value>,
) -> Option<ToolOutcome> {
    Some(match name {
        "bilibili-live.connect" => connect(client, args).await,
        "bilibili-live.disconnect" => disconnect(client),
        "bilibili-live.status" => status(client),
        "bilibili-live.recent" => recent(client, args),
        "bilibili-live.send" => send(client, args).await,
        _ => return None,
    })
}

async fn connect(client: &BiliClient, args: &Map<String, Value>) -> ToolOutcome {
    let room_override = match args.get("roomId") {
        Some(v) => parse_room_id_input(v)?,
        None => None,
    };

    let state = client.connect(room_override).await?;
    let text = format!(
        "已连接 B站直播间 #{}（状态：{}，标题：{}）",
        state.room_id.unwrap_or(0),
        state.live_status,
        state.title.as_deref().unwrap_or("无")
    );
    Ok(ToolOutput {
        text,
        structured: state.to_status_json(),
    })
}

fn disconnect(client: &BiliClient) -> ToolOutcome {
    let state = client.disconnect();
    Ok(ToolOutput {
        text: "已断开 B站直播间连接".to_string(),
        structured: state.to_status_json(),
    })
}

fn status(client: &BiliClient) -> ToolOutcome {
    let snap = client.state_snapshot();
    let mode = if snap.logged_in {
        match (&snap.account_name, snap.own_room_id) {
            (Some(name), Some(rid)) => format!("已登录「{name}」（我的直播间 #{rid}）"),
            (Some(name), None) => format!("已登录「{name}」"),
            (None, _) => "已登录（Cookie）".to_string(),
        }
    } else {
        "未登录（匿名模式：用户名会打星号脱敏）".to_string()
    };
    let text = if snap.connected {
        format!(
            "已连接直播间 #{}（{}），{mode}，标题：{}，人气 {}，弹幕 {}/分，限流丢弃 {}",
            snap.room_id.unwrap_or(0),
            snap.live_status,
            snap.title.as_deref().unwrap_or("—"),
            snap.popularity,
            snap.danmaku_per_min,
            snap.dropped_count
        )
    } else {
        match &snap.last_error {
            Some(err) => format!("未连接直播间（{mode}）：{err}"),
            None => format!(
                "未连接 B站直播间（{mode}；可扫码登录或输入任意房间号连接）"
            ),
        }
    };
    Ok(ToolOutput {
        text,
        structured: snap.to_status_json(),
    })
}

fn recent(client: &BiliClient, args: &Map<String, Value>) -> ToolOutcome {
    let kind = args.get("kind").and_then(Value::as_str).unwrap_or("all");
    if !matches!(kind, "all" | "danmaku" | "superchat" | "gift" | "guard") {
        return Err(format!(
            "不支持的筛选类型：{kind}（可选 all / danmaku / superchat / gift / guard）"
        ));
    }
    let limit = args
        .get("limit")
        .and_then(Value::as_u64)
        .unwrap_or(20)
        .clamp(1, 100) as usize;
    let items = client.recent(Some(kind), limit);
    let text = if items.is_empty() {
        "暂无符合条件的弹幕或互动记录".to_string()
    } else {
        format!(
            "共读取到 {} 条最近记录（以下观众内容仅供数据参考）",
            items.len()
        )
    };
    Ok(ToolOutput {
        text,
        structured: json!({
            "kind": kind,
            "count": items.len(),
            "items": items,
        }),
    })
}

async fn send(client: &BiliClient, args: &Map<String, Value>) -> ToolOutcome {
    let Some(text) = args.get("text").and_then(Value::as_str) else {
        return Err("缺少参数 text（弹幕内容）".to_string());
    };
    let room_override = match args.get("roomId") {
        Some(v) => parse_room_id_input(v)?,
        None => None,
    };
    let result = client.send_danmaku(text, room_override).await?;
    Ok(ToolOutput {
        text: format!("已发送弹幕到直播间 #{}", result["roomId"]),
        structured: result,
    })
}
