--[[kotone
id = "gift-guard-thanks"
name = "高价值礼物与上舰感谢"
description = "收到达到门槛价值的礼物或观众开通大航海（上舰）时，自动语音致谢并弹出悬浮窗一行字。"
on = { event = ["bilibili-live.gift", "bilibili-live.guard"], mode = "queued" }
default_enabled = true

[[params]]
id = "min_gift_cny"
type = "number"
label = "礼物致谢门槛（元）"
description = "礼物总价值达到该金额（人民币元）时触发感谢；观众上舰无论金额总是致谢。"
default = 10
min = 0
max = 100000
tags = ["礼物", "上舰", "感谢"]

[[params]]
id = "notify_mode"
type = "enum"
label = "感谢提醒方式"
description = "触发致谢时使用语音与一行字（both）、仅语音（say）或仅悬浮窗一行字（line）。"
options = ["both", "say", "line"]
default = "both"
tags = ["提醒", "感谢"]
]]

local function trim(s)
  if type(s) ~= "string" then
    return ""
  end
  return (s:gsub("^%s+", ""):gsub("%s+$", ""))
end

local function clip(s, max_chars)
  s = trim((s:gsub("[\r\n]+", " ")))
  local len = utf8.len(s)
  if not len or len <= max_chars then
    return s
  end
  local idx = utf8.offset(s, max_chars)
  if idx then
    return s:sub(1, idx - 1) .. "…"
  end
  return s
end

local user = clip(args.user or "老板", 16)
local count = math.max(1, math.floor(tonumber(args.count) or 1))
local msg = nil

if args.guard_name ~= nil or args.guard_level ~= nil then
  local guard_name = clip(args.guard_name or "舰长", 12)
  msg = "感谢 " .. user .. " 开通 " .. tostring(count) .. " 个" .. guard_name
else
  local min_gift = tonumber(args.min_gift_cny) or 10
  local total_val = tonumber(args.total_value_cny) or 0
  if total_val < min_gift then
    return
  end
  local gift_name = clip(args.gift_name or "礼物", 16)
  msg = "感谢 " .. user .. " 送出的 " .. tostring(count) .. " 个" .. gift_name
end

local mode = args.notify_mode or "both"
if mode == "both" or mode == "say" then
  say(msg, { urgency = 1, expires = 8 })
end
if mode == "both" or mode == "line" then
  line(clip(msg, 40), { tone = "good" })
end
