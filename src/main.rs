//! `kotone-plugin-bilibili-live.exe`：基于 MCP 2025-11-25 与 B站直播协议的直播副驾插件。

use kotone_plugin_bilibili_live::bridge;
use kotone_plugin_bilibili_live::client::BiliClient;
use kotone_plugin_bilibili_live::state::BiliConfig;

const HELP: &str = "kotone-plugin-bilibili-live：B站直播副驾插件（MCP 2025-11-25）。
由 MCP 宿主（如 Kotone）经标准输入输出启动。

环境变量（独立运行时可选）：
  BILI_ROOM_ID            B站直播间号（支持短号）
  BILI_COOKIE             B站 Cookie（含 SESSDATA、bili_jct、buvid3）
  BILI_OPEN_APP_ID        开放平台 AppID（选填）
  BILI_OPEN_CODE          主播身份码（选填）
  BILI_RATE_LIMIT_PER_SEC 每秒弹幕上限（1-20，默认 15）
  BILI_BANNED_WORDS       逗号或换行分隔的屏蔽词列表";

#[tokio::main]
async fn main() {
    let arg = std::env::args().nth(1);
    match arg.as_deref() {
        Some("--version" | "-V") => {
            println!("{} {}", bridge::NAME, bridge::VERSION);
            return;
        }
        Some("--help" | "-h") => {
            println!("{HELP}");
            return;
        }
        Some(other) => {
            eprintln!("不认识的参数：{other}\n\n{HELP}");
            std::process::exit(2);
        }
        None => {}
    }

    let client = BiliClient::new(BiliConfig::from_env());
    if let Err(err) = bridge::serve_stdio(client).await {
        eprintln!("MCP 服务运行失败：{err}");
        std::process::exit(1);
    }
}
