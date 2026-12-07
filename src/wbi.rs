//! B站 Web 接口 WBI 签名实现（参考 SocialSisterYi/bilibili-API-collect）。

use md5::{Digest, Md5};

/// WBI 混淆密钥重排索引表（64 字节）。
pub const MIXIN_KEY_ENC_TAB: [usize; 64] = [
    46, 47, 18, 2, 53, 8, 23, 32, 15, 50, 10, 31, 58, 3, 45, 35, 27, 43, 5, 49, 33, 9, 42, 19, 29,
    28, 14, 39, 12, 38, 41, 13, 37, 48, 7, 16, 24, 55, 40, 61, 26, 17, 0, 1, 60, 51, 30, 4, 22, 25,
    54, 21, 56, 59, 6, 63, 57, 62, 11, 36, 20, 34, 44, 52,
];

/// 对 `img_key + sub_key` 按 `MIXIN_KEY_ENC_TAB` 重排并取前 32 位。
pub fn mixin_key(img_key: &str, sub_key: &str) -> String {
    let raw = format!("{img_key}{sub_key}");
    let bytes = raw.as_bytes();
    let mut out = String::with_capacity(32);
    for &idx in &MIXIN_KEY_ENC_TAB {
        if let Some(&b) = bytes.get(idx) {
            out.push(b as char);
            if out.len() == 32 {
                break;
            }
        }
    }
    out
}

/// 从 `wbi_img.img_url` / `sub_url` 提取文件名主干（例如 `7cd084941338484aae1ad9425b84077c`）。
pub fn extract_key_stem(url: &str) -> Option<String> {
    let trimmed = url.trim();
    let without_query = trimmed.split('?').next().unwrap_or(trimmed);
    let file = without_query.rsplit('/').next()?;
    let stem = file.split('.').next().unwrap_or(file);
    (!stem.is_empty()).then(|| stem.to_string())
}

/// 过滤参数值中的特殊字符 `!'()*`。
pub fn filter_value(val: &str) -> String {
    val.chars()
        .filter(|c| !matches!(c, '!' | '\'' | '(' | ')' | '*'))
        .collect()
}

/// 按 RFC 3986 / JS `encodeURIComponent` 风格编码（空格为 `%20`，大写十六进制）。
pub fn percent_encode(input: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(input.len());
    for &b in input.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push('%');
            out.push(HEX[(b >> 4) as usize] as char);
            out.push(HEX[(b & 0x0F) as usize] as char);
        }
    }
    out
}

/// 计算 WBI 签名后的完整参数列表（包含 `wts` 与 `w_rid`）及有序 query 字符串。
pub fn sign_wbi(
    params: &[(&str, &str)],
    img_key: &str,
    sub_key: &str,
    wts: u64,
) -> (Vec<(String, String)>, String) {
    let key = mixin_key(img_key, sub_key);
    let mut pairs: Vec<(String, String)> = params
        .iter()
        .map(|(k, v)| (k.to_string(), filter_value(v)))
        .collect();
    pairs.push(("wts".to_string(), wts.to_string()));
    pairs.sort_by(|a, b| a.0.cmp(&b.0));

    let query: String = pairs
        .iter()
        .map(|(k, v)| format!("{}={}", percent_encode(k), percent_encode(v)))
        .collect::<Vec<_>>()
        .join("&");

    let mut hasher = Md5::new();
    hasher.update(query.as_bytes());
    hasher.update(key.as_bytes());
    let digest = hasher.finalize();
    let w_rid: String = digest.iter().map(|b| format!("{b:02x}")).collect();

    let signed_query = format!("{query}&w_rid={w_rid}");
    pairs.push(("w_rid".to_string(), w_rid));
    (pairs, signed_query)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_known_bilibili_api_collect_wbi_vector() {
        let img_key = "7cd084941338484aae1ad9425b84077c";
        let sub_key = "4932caff0ff746eab6f01bf08b70ac45";
        assert_eq!(
            mixin_key(img_key, sub_key),
            "ea1db124af3c7062474693fa704f4ff8"
        );

        let (pairs, query) = sign_wbi(
            &[("foo", "114"), ("bar", "514"), ("baz", "1919810")],
            img_key,
            sub_key,
            1702204169,
        );
        let w_rid = pairs
            .iter()
            .find(|(k, _)| k == "w_rid")
            .map(|(_, v)| v.as_str())
            .unwrap();
        assert_eq!(w_rid, "6149fdadf571698ca7e6a567265cd0ee");
        assert_eq!(
            query,
            "bar=514&baz=1919810&foo=114&wts=1702204169&w_rid=6149fdadf571698ca7e6a567265cd0ee"
        );
    }

    #[test]
    fn extracts_key_stem_and_filters_special_chars() {
        assert_eq!(
            extract_key_stem("https://i0.hdslb.com/bfs/wbi/7cd084941338484aae1ad9425b84077c.png")
                .as_deref(),
            Some("7cd084941338484aae1ad9425b84077c")
        );
        assert_eq!(filter_value("a!b'c(d)e*f"), "abcdef");
    }
}
