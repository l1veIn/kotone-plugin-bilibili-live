# kotone-plugin-bilibili-live

[Kotone](https://github.com/l1veIn/kotone) 的 B站直播副驾插件，遵循 **Kotone 插件标准 0.2**，通过 B站直播 HTTPS + WebSocket 协议实时接收弹幕、醒目留言（SC）、礼物与上舰消息，支持直播间面板、点歌联动与弹幕回复。

- 单个独立可执行文件（Rust），无需 Node.js 或 Python 运行环境；
- 内置 WBI 签名、16 字节二进制帧编解码与 Zlib / Brotli 递归解压、断线指数退避重连（1s–30s）；
- 内置礼物连击聚合（1.5s 窗口）、滑动窗口限流（上限 20 条/秒，超限计入 `droppedCount`）与屏蔽词过滤；
- 提供 **MCP 2025-11-25** 工具、**MCP App** 直播副驾面板（`ui://bilibili-live/home`）、状态同步、全部标记 `untrusted = true` 的互动事件与 4 条自带自动化；
- 协议实现参考社区开源项目 [`SocialSisterYi/bilibili-API-collect`](https://github.com/SocialSisterYi/bilibili-API-collect) 与 [`xfgryujk/blivedm`](https://github.com/xfgryujk/blivedm)（MIT 许可）。

## 功能概览

### 工具（`[[tools]]`）

| 工具 | 影响分级 | 说明 | 参数 |
| --- | --- | --- | --- |
| `bilibili-live.connect` | `local` | 连接指定 B站直播间（支持短号自动换真实房间号） | `roomId`（可选） |
| `bilibili-live.disconnect` | `local` | 主动断开当前直播间连接并停止自动重连 | 无 |
| `bilibili-live.status` | `read` | 查看连接状态、真实房间号、开播状态、标题、人气、每分钟弹幕速率与丢弃数 | 无 |
| `bilibili-live.recent` | `read` | 读取最近缓存的弹幕/SC/礼物/上舰记录（观众输入均为不可信数据） | `kind`、`limit`（可选） |
| `bilibili-live.send` | `external` | 向直播间发送一条弹幕（不超过 40 字，需设置 Cookie） | `text`、`roomId`（可选） |

### 事件（`[[events]]`，均带 `untrusted = true`）与共享状态（`[state]`）

- `bilibili-live.danmaku`：收到弹幕（`user`、`text`、`medal`、`guardLevel`）
- `bilibili-live.superchat`：收到醒目留言（`user`、`text`、`priceCny`）
- `bilibili-live.gift`：收到连击聚合后的礼物（`user`、`giftName`、`count`、`totalValueCny`）
- `bilibili-live.guard`：观众上舰（`user`、`guardLevel`、`guardName`、`count`）
- `bilibili-live.live_changed`：开播状态（`LIVE` / `PREPARING` / `ROUND`）或标题变更（`liveStatus`、`title`）
- 状态表 `[state]`：`connected`、`roomId`、`liveStatus`、`title`、`popularity`、`danmakuPerMin`、`droppedCount`

### 自带的自动化（`automations/`）

- `sc-priority-announce.luau`：高额醒目留言优先语音播报与悬浮窗提醒（默认开启）；
- `gift-guard-thanks.luau`：高价值礼物与观众上舰自动致谢（默认开启）；
- `sc-song-request.luau`：醒目留言带点歌前缀时联动网易云音乐（`music.player`）自动点播（默认关闭）；
- `teamfight-ai-reply.luau`：弹幕提问智能接话并发送回复弹幕（默认关闭）。

## 安装到 Kotone

```sh
kotone-cli plugin install market:bilibili-live
# 或从 GitHub Releases 直装：
kotone-cli plugin install https://github.com/l1veIn/kotone-plugin-bilibili-live
```

## 编译与测试

```sh
cargo test
cargo build --release
```

---

## English

Bilibili Live Copilot plugin for [Kotone](https://github.com/l1veIn/kotone), built on **MCP 2025-11-25** and **Kotone Plugin Standard 0.2**.

- Standalone single binary in Rust (zero path dependencies);
- Implements Bilibili WBI signing, 16-byte binary WebSocket frame codec with recursive Zlib & Brotli decompression, exponential-backoff auto-reconnect (1s–30s), 1.5s gift combo aggregation, configurable rate limiter (capped at 20 events/sec with `droppedCount`), and banned-word filtering;
- Includes 5 MCP tools (`bilibili-live.connect`, `bilibili-live.disconnect`, `bilibili-live.status`, `bilibili-live.recent`, `bilibili-live.send`), MCP App dashboard (`ui://bilibili-live/home`), 5 `untrusted = true` events, skill guide, and 4 bundled Luau automations (`sc-priority-announce`, `gift-guard-thanks`, `sc-song-request`, `teamfight-ai-reply`).

Protocol details reference [`SocialSisterYi/bilibili-API-collect`](https://github.com/SocialSisterYi/bilibili-API-collect) and [`xfgryujk/blivedm`](https://github.com/xfgryujk/blivedm) (MIT). MIT licensed.
