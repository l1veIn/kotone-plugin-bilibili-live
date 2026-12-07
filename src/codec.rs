//! B站直播 WebSocket 二进制帧编解码、Zlib/Brotli 解压与事件解析（参考 blivedm 与 bilibili-API-collect）。

use std::io::Read;

use flate2::read::ZlibDecoder;
use hmac::{Hmac, Mac};
use md5::{Digest, Md5};
use serde_json::{json, Value};
use sha2::Sha256;

pub const HEADER_LEN: u16 = 16;

pub const PROTO_PLAIN: u16 = 0;
pub const PROTO_HEARTBEAT: u16 = 1;
pub const PROTO_ZLIB: u16 = 2;
pub const PROTO_BROTLI: u16 = 3;

pub const OP_HEARTBEAT: u32 = 2;
pub const OP_HEARTBEAT_REPLY: u32 = 3;
pub const OP_SEND_SMS_REPLY: u32 = 5;
pub const OP_AUTH: u32 = 7;
pub const OP_AUTH_REPLY: u32 = 8;

const MAX_DECOMPRESS_DEPTH: usize = 4;

/// 按 B站直播 16 字节大端帧头编码数据包。
pub fn encode_frame(op: u32, proto_ver: u16, seq: u32, body: &[u8]) -> Vec<u8> {
    let packet_len = (HEADER_LEN as usize + body.len()) as u32;
    let mut out = Vec::with_capacity(packet_len as usize);
    out.extend_from_slice(&packet_len.to_be_bytes());
    out.extend_from_slice(&HEADER_LEN.to_be_bytes());
    out.extend_from_slice(&proto_ver.to_be_bytes());
    out.extend_from_slice(&op.to_be_bytes());
    out.extend_from_slice(&seq.to_be_bytes());
    out.extend_from_slice(body);
    out
}

/// 构造 `op = 7` 进房认证包。
pub fn encode_auth(uid: u64, room_id: u64, token: &str, buvid: Option<&str>) -> Vec<u8> {
    let mut obj = serde_json::Map::new();
    obj.insert("uid".into(), json!(uid));
    obj.insert("roomid".into(), json!(room_id));
    obj.insert("protover".into(), json!(3));
    obj.insert("platform".into(), json!("web"));
    obj.insert("type".into(), json!(2));
    obj.insert("key".into(), json!(token));
    if let Some(b) = buvid.filter(|s| !s.trim().is_empty()) {
        obj.insert("buvid".into(), json!(b));
    }
    let body = serde_json::to_vec(&Value::Object(obj)).unwrap_or_default();
    encode_frame(OP_AUTH, PROTO_HEARTBEAT, 1, &body)
}

/// 构造 `op = 2` 心跳包。
pub fn encode_heartbeat(seq: u32) -> Vec<u8> {
    encode_frame(OP_HEARTBEAT, PROTO_HEARTBEAT, seq, b"[object Object]")
}

#[derive(Debug, Clone, PartialEq)]
pub enum DecodedFrame {
    AuthReply(Value),
    Popularity(u32),
    Command(Value),
}

/// 解码二进制流中的一个或多个帧（自动递归解包 Zlib 与 Brotli 压缩体）。
pub fn decode_frames(data: &[u8]) -> Result<Vec<DecodedFrame>, String> {
    decode_frames_inner(data, 0)
}

fn decode_frames_inner(data: &[u8], depth: usize) -> Result<Vec<DecodedFrame>, String> {
    if depth > MAX_DECOMPRESS_DEPTH {
        return Err("压缩帧嵌套层数过多".to_string());
    }
    let mut frames = Vec::new();
    let mut offset = 0;

    while offset < data.len() {
        if data.len() - offset < HEADER_LEN as usize {
            return Err("帧头不足 16 字节".to_string());
        }
        let header = &data[offset..offset + 16];
        let packet_len = u32::from_be_bytes([header[0], header[1], header[2], header[3]]) as usize;
        let header_len = u16::from_be_bytes([header[4], header[5]]) as usize;
        let proto_ver = u16::from_be_bytes([header[6], header[7]]);
        let op = u32::from_be_bytes([header[8], header[9], header[10], header[11]]);
        let _seq = u32::from_be_bytes([header[12], header[13], header[14], header[15]]);

        if header_len < HEADER_LEN as usize || packet_len < header_len {
            return Err(format!(
                "非法帧长度：packet_len={packet_len}, header_len={header_len}"
            ));
        }
        if offset + packet_len > data.len() {
            return Err("帧长度超出缓冲区边界".to_string());
        }

        let body = &data[offset + header_len..offset + packet_len];
        offset += packet_len;

        match op {
            OP_AUTH_REPLY => {
                let val =
                    serde_json::from_slice::<Value>(body).unwrap_or_else(|_| json!({"code": 0}));
                frames.push(DecodedFrame::AuthReply(val));
            }
            OP_HEARTBEAT_REPLY => {
                if body.len() >= 4 {
                    let pop = u32::from_be_bytes([body[0], body[1], body[2], body[3]]);
                    frames.push(DecodedFrame::Popularity(pop));
                }
            }
            OP_SEND_SMS_REPLY => match proto_ver {
                PROTO_PLAIN | PROTO_HEARTBEAT => {
                    let val = serde_json::from_slice::<Value>(body)
                        .map_err(|e| format!("命令 JSON 解析失败：{e}"))?;
                    frames.push(DecodedFrame::Command(val));
                }
                PROTO_ZLIB => {
                    let mut decoder = ZlibDecoder::new(body);
                    let mut decompressed = Vec::new();
                    decoder
                        .read_to_end(&mut decompressed)
                        .map_err(|e| format!("Zlib 解压失败：{e}"))?;
                    frames.extend(decode_frames_inner(&decompressed, depth + 1)?);
                }
                PROTO_BROTLI => {
                    let mut decoder = brotli::Decompressor::new(body, 4096);
                    let mut decompressed = Vec::new();
                    decoder
                        .read_to_end(&mut decompressed)
                        .map_err(|e| format!("Brotli 解压失败：{e}"))?;
                    frames.extend(decode_frames_inner(&decompressed, depth + 1)?);
                }
                other => {
                    return Err(format!("不支持的协议版本 proto_ver={other}"));
                }
            },
            _ => {}
        }
    }

    Ok(frames)
}

/// 从 B站广播 JSON 命令中解析出的语义事件。
#[derive(Debug, Clone, PartialEq)]
pub enum LiveCommand {
    Danmaku {
        user: String,
        text: String,
        medal: Option<String>,
        guard_level: u32,
    },
    SuperChat {
        user: String,
        text: String,
        price_cny: f64,
    },
    Gift {
        user: String,
        gift_name: String,
        count: u64,
        total_value_cny: f64,
    },
    Guard {
        user: String,
        guard_level: u32,
        guard_name: String,
        count: u64,
    },
    LiveStarted,
    Preparing,
    RoomChange {
        title: String,
    },
}

pub fn guard_name_of(level: u32) -> &'static str {
    match level {
        1 => "总督",
        2 => "提督",
        3 => "舰长",
        _ => "大航海",
    }
}

/// 解析 B站直播（含网页广播与开放平台 `LIVE_OPEN_PLATFORM_*`）命令 JSON。
pub fn parse_command(val: &Value) -> Option<LiveCommand> {
    let cmd = val.get("cmd").and_then(Value::as_str)?;
    if cmd == "DANMU_MSG" || cmd.starts_with("DANMU_MSG:") {
        let info = val.get("info")?.as_array()?;
        let text = info.get(1)?.as_str()?.to_string();
        let user = info.get(2)?.get(1)?.as_str()?.to_string();
        let medal = info.get(3).and_then(Value::as_array).and_then(|arr| {
            let name = arr.get(1).and_then(Value::as_str).unwrap_or("").trim();
            if name.is_empty() {
                None
            } else {
                let lv = arr.first().and_then(Value::as_u64).unwrap_or(0);
                if lv > 0 {
                    Some(format!("{name} Lv.{lv}"))
                } else {
                    Some(name.to_string())
                }
            }
        });
        let guard_level = info.get(7).and_then(Value::as_u64).unwrap_or(0) as u32;
        return Some(LiveCommand::Danmaku {
            user,
            text,
            medal,
            guard_level,
        });
    }

    match cmd {
        "SUPER_CHAT_MESSAGE" | "SUPER_CHAT_MESSAGE_JPN" => {
            let data = val.get("data")?;
            let user = data
                .pointer("/user_info/uname")
                .and_then(Value::as_str)?
                .to_string();
            let text = data.get("message").and_then(Value::as_str)?.to_string();
            let price_cny = data.get("price").and_then(Value::as_f64).unwrap_or(0.0);
            Some(LiveCommand::SuperChat {
                user,
                text,
                price_cny,
            })
        }
        "SEND_GIFT" => {
            let data = val.get("data")?;
            let user = data.get("uname").and_then(Value::as_str)?.to_string();
            let gift_name = data.get("giftName").and_then(Value::as_str)?.to_string();
            let count = data.get("num").and_then(Value::as_u64).unwrap_or(1);
            let coin_type = data.get("coin_type").and_then(Value::as_str).unwrap_or("");
            let total_coin = data
                .get("total_coin")
                .and_then(Value::as_f64)
                .unwrap_or(0.0);
            let total_value_cny = if coin_type == "gold" {
                total_coin / 1000.0
            } else {
                0.0
            };
            Some(LiveCommand::Gift {
                user,
                gift_name,
                count,
                total_value_cny,
            })
        }
        "GUARD_BUY" => {
            let data = val.get("data")?;
            let user = data.get("username").and_then(Value::as_str)?.to_string();
            let guard_level = data.get("guard_level").and_then(Value::as_u64).unwrap_or(3) as u32;
            let guard_name = data
                .get("gift_name")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| guard_name_of(guard_level))
                .to_string();
            let count = data.get("num").and_then(Value::as_u64).unwrap_or(1);
            Some(LiveCommand::Guard {
                user,
                guard_level,
                guard_name,
                count,
            })
        }
        "LIVE" => Some(LiveCommand::LiveStarted),
        "PREPARING" => Some(LiveCommand::Preparing),
        "ROOM_CHANGE" => {
            let title = val
                .pointer("/data/title")
                .and_then(Value::as_str)?
                .to_string();
            Some(LiveCommand::RoomChange { title })
        }
        "LIVE_OPEN_PLATFORM_DM" => {
            let data = val.get("data")?;
            let user = data.get("uname").and_then(Value::as_str)?.to_string();
            let text = data.get("msg").and_then(Value::as_str)?.to_string();
            let medal_name = data
                .get("fans_medal_name")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            let medal_wearing = data
                .get("fans_medal_wearing_status")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let medal = if medal_wearing && !medal_name.is_empty() {
                let lv = data
                    .get("fans_medal_level")
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                Some(if lv > 0 {
                    format!("{medal_name} Lv.{lv}")
                } else {
                    medal_name.to_string()
                })
            } else {
                None
            };
            let guard_level = data.get("guard_level").and_then(Value::as_u64).unwrap_or(0) as u32;
            Some(LiveCommand::Danmaku {
                user,
                text,
                medal,
                guard_level,
            })
        }
        "LIVE_OPEN_PLATFORM_SUPER_CHAT" => {
            let data = val.get("data")?;
            let user = data.get("uname").and_then(Value::as_str)?.to_string();
            let text = data.get("message").and_then(Value::as_str)?.to_string();
            let price_cny = data.get("rmb").and_then(Value::as_f64).unwrap_or(0.0);
            Some(LiveCommand::SuperChat {
                user,
                text,
                price_cny,
            })
        }
        "LIVE_OPEN_PLATFORM_SEND_GIFT" => {
            let data = val.get("data")?;
            let user = data.get("uname").and_then(Value::as_str)?.to_string();
            let gift_name = data.get("gift_name").and_then(Value::as_str)?.to_string();
            let count = data.get("gift_num").and_then(Value::as_u64).unwrap_or(1);
            let paid = data.get("paid").and_then(Value::as_bool).unwrap_or(false);
            let price_coin = data.get("price").and_then(Value::as_f64).unwrap_or(0.0);
            let total_value_cny = if paid {
                (price_coin * count as f64) / 1000.0
            } else {
                0.0
            };
            Some(LiveCommand::Gift {
                user,
                gift_name,
                count,
                total_value_cny,
            })
        }
        "LIVE_OPEN_PLATFORM_GUARD" => {
            let data = val.get("data")?;
            let user = data
                .pointer("/user_info/uname")
                .and_then(Value::as_str)?
                .to_string();
            let guard_level = data.get("guard_level").and_then(Value::as_u64).unwrap_or(3) as u32;
            let guard_name = guard_name_of(guard_level).to_string();
            let count = data.get("guard_num").and_then(Value::as_u64).unwrap_or(1);
            Some(LiveCommand::Guard {
                user,
                guard_level,
                guard_name,
                count,
            })
        }
        _ => None,
    }
}

/// 生成 B站直播开放平台请求签名头（HMAC-SHA256）。
pub fn sign_open_platform_headers(
    body: &str,
    access_key_id: &str,
    access_key_secret: &str,
    timestamp: u64,
    nonce: &str,
) -> Vec<(String, String)> {
    let mut md5 = Md5::new();
    md5.update(body.as_bytes());
    let content_md5: String = md5.finalize().iter().map(|b| format!("{b:02x}")).collect();

    let mut headers = vec![
        ("x-bili-accesskeyid".to_string(), access_key_id.to_string()),
        ("x-bili-content-md5".to_string(), content_md5.clone()),
        (
            "x-bili-signature-method".to_string(),
            "HMAC-SHA256".to_string(),
        ),
        ("x-bili-signature-nonce".to_string(), nonce.to_string()),
        ("x-bili-signature-version".to_string(), "1.0".to_string()),
        ("x-bili-timestamp".to_string(), timestamp.to_string()),
    ];
    headers.sort_by(|a, b| a.0.cmp(&b.0));

    let sign_str = headers
        .iter()
        .map(|(k, v)| format!("{k}:{v}"))
        .collect::<Vec<_>>()
        .join("\n");

    let mut mac = Hmac::<Sha256>::new_from_slice(access_key_secret.as_bytes())
        .expect("HMAC accepts any key length");
    mac.update(sign_str.as_bytes());
    let sig: String = mac
        .finalize()
        .into_bytes()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();

    headers.push(("Authorization".to_string(), sig));
    headers
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::write::ZlibEncoder;
    use flate2::Compression;
    use std::io::Write;

    #[test]
    fn encodes_and_decodes_auth_and_popularity() {
        let auth = encode_auth(12345, 22637261, "tok_abc", Some("buv_xyz"));
        assert!(auth.len() > 16);
        let len = u32::from_be_bytes([auth[0], auth[1], auth[2], auth[3]]) as usize;
        assert_eq!(len, auth.len());
        let body: Value = serde_json::from_slice(&auth[16..]).unwrap();
        assert_eq!(body["uid"], 12345);
        assert_eq!(body["roomid"], 22637261);
        assert_eq!(body["protover"], 3);
        assert_eq!(body["key"], "tok_abc");
        assert_eq!(body["buvid"], "buv_xyz");

        let pop_pkt = encode_frame(
            OP_HEARTBEAT_REPLY,
            PROTO_HEARTBEAT,
            1,
            &98765u32.to_be_bytes(),
        );
        let decoded = decode_frames(&pop_pkt).unwrap();
        assert_eq!(decoded, vec![DecodedFrame::Popularity(98765)]);
    }

    #[test]
    fn decompresses_recursive_zlib_and_brotli_frames() {
        let cmd1 = json!({"cmd": "LIVE"});
        let cmd2 =
            json!({"cmd": "DANMU_MSG", "info": [[], "hello", [1, "Alice"], [], [], [], [], 3]});
        let mut inner = encode_frame(
            OP_SEND_SMS_REPLY,
            PROTO_PLAIN,
            1,
            &serde_json::to_vec(&cmd1).unwrap(),
        );
        inner.extend(encode_frame(
            OP_SEND_SMS_REPLY,
            PROTO_PLAIN,
            1,
            &serde_json::to_vec(&cmd2).unwrap(),
        ));

        // Zlib
        let mut zenc = ZlibEncoder::new(Vec::new(), Compression::default());
        zenc.write_all(&inner).unwrap();
        let zbytes = zenc.finish().unwrap();
        let zpkt = encode_frame(OP_SEND_SMS_REPLY, PROTO_ZLIB, 1, &zbytes);
        let zdecoded = decode_frames(&zpkt).unwrap();
        assert_eq!(zdecoded.len(), 2);
        assert_eq!(zdecoded[0], DecodedFrame::Command(cmd1.clone()));
        assert_eq!(zdecoded[1], DecodedFrame::Command(cmd2.clone()));

        // Brotli
        let mut bbytes = Vec::new();
        {
            let mut benc = brotli::CompressorWriter::new(&mut bbytes, 4096, 5, 22);
            benc.write_all(&inner).unwrap();
        }
        let bpkt = encode_frame(OP_SEND_SMS_REPLY, PROTO_BROTLI, 1, &bbytes);
        let bdecoded = decode_frames(&bpkt).unwrap();
        assert_eq!(bdecoded.len(), 2);
        assert_eq!(bdecoded[0], DecodedFrame::Command(cmd1));
        assert_eq!(bdecoded[1], DecodedFrame::Command(cmd2));
    }

    #[test]
    fn parses_danmaku_sc_gift_guard_commands() {
        let dm = json!({
            "cmd": "DANMU_MSG:4:0:2:2:2:0",
            "info": [[], "好耶", [1001, "路人甲"], [12, "小牌子"], [], [], [], 3]
        });
        assert_eq!(
            parse_command(&dm),
            Some(LiveCommand::Danmaku {
                user: "路人甲".into(),
                text: "好耶".into(),
                medal: Some("小牌子 Lv.12".into()),
                guard_level: 3,
            })
        );

        let sc = json!({
            "cmd": "SUPER_CHAT_MESSAGE",
            "data": { "user_info": { "uname": "富哥" }, "message": "点歌 稻香", "price": 50 }
        });
        assert_eq!(
            parse_command(&sc),
            Some(LiveCommand::SuperChat {
                user: "富哥".into(),
                text: "点歌 稻香".into(),
                price_cny: 50.0,
            })
        );

        let gift = json!({
            "cmd": "SEND_GIFT",
            "data": { "uname": "观众乙", "giftName": "小花花", "num": 5, "coin_type": "gold", "total_coin": 500 }
        });
        assert_eq!(
            parse_command(&gift),
            Some(LiveCommand::Gift {
                user: "观众乙".into(),
                gift_name: "小花花".into(),
                count: 5,
                total_value_cny: 0.5,
            })
        );

        let guard = json!({
            "cmd": "GUARD_BUY",
            "data": { "username": "船员", "guard_level": 3, "gift_name": "舰长", "num": 1 }
        });
        assert_eq!(
            parse_command(&guard),
            Some(LiveCommand::Guard {
                user: "船员".into(),
                guard_level: 3,
                guard_name: "舰长".into(),
                count: 1,
            })
        );
    }

    #[test]
    fn signs_open_platform_hmac_sha256_headers() {
        let hdrs = sign_open_platform_headers("{\"code\":\"123\"}", "ak", "sk", 1700000000, "n1");
        assert!(hdrs.iter().any(|(k, _)| k == "Authorization"));
        assert!(hdrs
            .iter()
            .any(|(k, v)| k == "x-bili-signature-method" && v == "HMAC-SHA256"));
    }
}
