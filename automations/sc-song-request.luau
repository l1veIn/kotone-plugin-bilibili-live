--[[kotone
id = "sc-song-request"
name = "醒目留言点歌联动"
description = "收到带有指定点歌前缀的醒目留言（SC）时，自动调用网易云音乐插件点播对应歌曲。"
on = { event = ["bilibili-live.superchat"], mode = "queued" }
default_enabled = false

[[params]]
id = "prefix"
type = "string"
label = "点歌触发前缀"
description = "醒目留言以该文本开头时提取后面的歌名去网易云音乐搜索并播放。"
default = "点歌 "
tags = ["点歌", "SC", "音乐"]

[[params]]
id = "min_price_cny"
type = "number"
label = "点歌最低金额（元）"
description = "只有金额不低于该门槛（人民币元）的醒目留言才会触发自动点歌。"
default = 10
min = 0
max = 100000
tags = ["点歌", "SC"]
]]

local function trim(s)
  if type(s) ~= "string" then
    return ""
  end
  return (s:gsub("^%s+", ""):gsub("%s+$", ""))
end

local min_price = tonumber(args.min_price_cny) or 10
local price = tonumber(args.price_cny) or 0
if price < min_price then
  return
end

local text = trim(args.text or "")
if text == "" then
  return
end

local prefix = args.prefix or "点歌 "
if prefix == "" then
  prefix = "点歌 "
end

local query = nil
if text:sub(1, #prefix) == prefix then
  query = trim(text:sub(#prefix + 1))
else
  local trimmed_prefix = trim(prefix)
  if trimmed_prefix ~= "" and text:sub(1, #trimmed_prefix) == trimmed_prefix then
    query = trim(text:sub(#trimmed_prefix + 1))
  end
end

if not query or query == "" then
  return
end

local ok, res = pcall(function()
  return tool("music.player", { action = "play", query = query })
end)
if ok and res then
  local user = trim(args.user or "观众")
  line("SC 点歌 · 已为 " .. user .. " 点播", { tone = "good" })
end
