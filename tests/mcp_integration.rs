//! MCP 2025-11-25 协议与 Kotone Bridge 双向 JSON-RPC 集成测试。

use std::time::Instant;

use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

use kotone_plugin_bilibili_live::bridge;
use kotone_plugin_bilibili_live::client::BiliClient;
use kotone_plugin_bilibili_live::codec::LiveCommand;
use kotone_plugin_bilibili_live::state::BiliConfig;

async fn read_json_line(
    reader: &mut BufReader<tokio::io::ReadHalf<tokio::io::DuplexStream>>,
) -> Value {
    let mut line = String::new();
    let n = reader.read_line(&mut line).await.expect("read line");
    assert!(n > 0, "unexpected EOF");
    serde_json::from_str(line.trim()).expect("valid JSON line")
}

async fn write_json_line(writer: &mut tokio::io::WriteHalf<tokio::io::DuplexStream>, msg: Value) {
    let mut s = serde_json::to_string(&msg).unwrap();
    s.push('\n');
    writer.write_all(s.as_bytes()).await.unwrap();
    writer.flush().await.unwrap();
}

#[tokio::test]
async fn mcp_initialize_tools_and_resources_end_to_end() {
    let (client_io, server_io) = tokio::io::duplex(64 * 1024);
    let (client_r, mut client_w) = tokio::io::split(client_io);
    let (server_r, server_w) = tokio::io::split(server_io);

    let bili = BiliClient::new(BiliConfig::default());
    let bili_ref = bili.clone();
    let server_task = tokio::spawn(async move {
        bridge::serve_streams(server_r, server_w, bili_ref)
            .await
            .unwrap();
    });

    let mut reader = BufReader::new(client_r);

    // 1. initialize with Kotone bridge capability
    write_json_line(
        &mut client_w,
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-11-25",
                "capabilities": { "experimental": { "kotone": { "bridgeApi": 1 } } },
                "clientInfo": { "name": "test-host", "version": "0.2.0" }
            }
        }),
    )
    .await;
    let init_resp = read_json_line(&mut reader).await;
    assert_eq!(init_resp["id"], 1);
    assert_eq!(init_resp["result"]["protocolVersion"], "2025-11-25");
    assert_eq!(
        init_resp["result"]["serverInfo"]["name"],
        "kotone-plugin-bilibili-live"
    );

    // 2. notifications/initialized -> server requests kotone/settings.get & secret.get & state.patch
    write_json_line(
        &mut client_w,
        json!({
            "jsonrpc": "2.0",
            "method": "notifications/initialized",
            "params": {}
        }),
    )
    .await;

    // Handle bidirectional bridge requests from server until state.patch arrives
    let mut saw_state_patch = false;
    for _ in 0..8 {
        let req = read_json_line(&mut reader).await;
        let Some(method) = req.get("method").and_then(Value::as_str) else {
            break;
        };
        let req_id = req.get("id").cloned().unwrap();
        match method {
            "kotone/settings.get" => {
                write_json_line(
                    &mut client_w,
                    json!({
                        "jsonrpc": "2.0",
                        "id": req_id,
                        "result": {
                            "values": {
                                "rate_limit_per_sec": 10,
                                "banned_words": "禁词"
                            }
                        }
                    }),
                )
                .await;
            }
            "kotone/secret.get" => {
                write_json_line(
                    &mut client_w,
                    json!({
                        "jsonrpc": "2.0",
                        "id": req_id,
                        "result": { "value": null }
                    }),
                )
                .await;
            }
            "kotone/state.patch" => {
                saw_state_patch = true;
                write_json_line(
                    &mut client_w,
                    json!({ "jsonrpc": "2.0", "id": req_id, "result": {} }),
                )
                .await;
                break;
            }
            _ => {
                write_json_line(
                    &mut client_w,
                    json!({ "jsonrpc": "2.0", "id": req_id, "result": {} }),
                )
                .await;
            }
        }
    }
    assert!(saw_state_patch, "expected initial kotone/state.patch");

    // 3. tools/list
    write_json_line(
        &mut client_w,
        json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list", "params": {} }),
    )
    .await;
    let tools_resp = read_json_line(&mut reader).await;
    let tools = tools_resp["result"]["tools"].as_array().unwrap();
    let names: Vec<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
    assert_eq!(
        names,
        vec![
            "bilibili-live.login",
            "bilibili-live.logout",
            "bilibili-live.connect",
            "bilibili-live.disconnect",
            "bilibili-live.status",
            "bilibili-live.recent",
            "bilibili-live.send",
        ]
    );

    // 4. Inject a SuperChat & Danmaku into client and verify tools/call bilibili-live.recent + bilibili-live.status
    bili.handle_live_command(
        LiveCommand::SuperChat {
            user: "测试观众".into(),
            text: "点歌 晴天".into(),
            price_cny: 30.0,
        },
        Instant::now(),
    );
    // Drain the emitted kotone/event.emit
    let ev_req = read_json_line(&mut reader).await;
    assert_eq!(ev_req["method"], "kotone/event.emit");
    assert_eq!(ev_req["params"]["event"], "bilibili-live.superchat");
    assert_eq!(ev_req["params"]["data"]["priceCny"], 30.0);
    write_json_line(
        &mut client_w,
        json!({ "jsonrpc": "2.0", "id": ev_req["id"], "result": {} }),
    )
    .await;

    write_json_line(
        &mut client_w,
        json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": { "name": "bilibili-live.recent", "arguments": { "kind": "superchat", "limit": 10 } }
        }),
    )
    .await;
    let recent_resp = read_json_line(&mut reader).await;
    assert_eq!(recent_resp["result"]["isError"], false);
    assert_eq!(
        recent_resp["result"]["structuredContent"]["items"][0]["user"],
        "测试观众"
    );

    // 5. tools/call bilibili-live.status
    write_json_line(
        &mut client_w,
        json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "tools/call",
            "params": { "name": "bilibili-live.status", "arguments": {} }
        }),
    )
    .await;
    let status_resp = read_json_line(&mut reader).await;
    assert_eq!(status_resp["result"]["isError"], false);
    assert_eq!(
        status_resp["result"]["structuredContent"]["connected"],
        false
    );

    // 6. tools/call bilibili-live.send without room/cookie returns friendly isError=true
    write_json_line(
        &mut client_w,
        json!({
            "jsonrpc": "2.0",
            "id": 5,
            "method": "tools/call",
            "params": { "name": "bilibili-live.send", "arguments": { "text": "你好" } }
        }),
    )
    .await;
    let send_resp = read_json_line(&mut reader).await;
    assert_eq!(send_resp["result"]["isError"], true);

    // 7. resources/list & resources/read
    write_json_line(
        &mut client_w,
        json!({ "jsonrpc": "2.0", "id": 6, "method": "resources/list", "params": {} }),
    )
    .await;
    let rlist = read_json_line(&mut reader).await;
    let resources = rlist["result"]["resources"].as_array().unwrap();
    assert_eq!(resources.len(), 2);

    write_json_line(
        &mut client_w,
        json!({
            "jsonrpc": "2.0",
            "id": 7,
            "method": "resources/read",
            "params": { "uri": "ui://bilibili-live/home" }
        }),
    )
    .await;
    let rhome = read_json_line(&mut reader).await;
    let html = rhome["result"]["contents"][0]["text"].as_str().unwrap();
    assert!(html.contains("B站直播副驾"));

    write_json_line(
        &mut client_w,
        json!({
            "jsonrpc": "2.0",
            "id": 8,
            "method": "resources/read",
            "params": { "uri": "kotone://manifest" }
        }),
    )
    .await;
    let rman = read_json_line(&mut reader).await;
    let m_json: Value =
        serde_json::from_str(rman["result"]["contents"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(m_json["id"], "bilibili-live");

    drop(client_w);
    drop(reader);
    server_task.await.unwrap();
}
