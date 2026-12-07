--[[kotone
id = "sc-priority-announce"
name = "醒目留言优先播报"
description = "收到达到门槛金额的醒目留言（SC）时，立刻用语音和悬浮窗一行字提醒主播。"
on = { event = ["bilibili-live.superchat"], mode = "queued" }
default_enabled = true

[[params]]
id = "min_price_cny"
type = "number"
label = "最低醒目留言金额（元）"
description = "只有金额不低于这个数（人民币元）的醒目留言才会触发优先播报。"
default = 30
min = 0
max = 100000
tags = ["SC", "醒目留言", "播报"]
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

local min_price = tonumber(args.min_price_cny) or 30
local price = tonumber(args.price_cny) or 0
if price < min_price then
  return
end

local user = clip(args.user or "观众", 16)
local text = clip(args.text or "", 48)
local price_str = tostring(math.floor(price + 0.5))

say("收到 " .. user .. " 的 " .. price_str .. " 元醒目留言", { urgency = 2, expires = 10 })
if text ~= "" then
  line("SC ¥" .. price_str .. " · " .. user .. "：" .. text, { tone = "good" })
else
  line("SC ¥" .. price_str .. " · " .. user, { tone = "good" })
end
