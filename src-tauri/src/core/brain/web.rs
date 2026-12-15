//! 联网搜索/抓取（换脑子第一阶段）：tools.py web_search/web_fetch 等价。
//! DuckDuckGo HTML（走系统代理）优先、必应 RSS（直连）兜底；
//! web_fetch 直连→代理，重定向逐跳复检 SSRF，边读边限 1MB。

use super::super::policy;
use super::llm::{http_request, http_request_no_redirect, HttpResult};
use super::store::truncate_chars;

const MAX_FETCH_BYTES: usize = 1_000_000;

fn percent_encode(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out: Vec<u8> = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap_or("");
            if let Ok(v) = u8::from_str_radix(hex, 16) {
                out.push(v);
                i += 3;
                continue;
            }
        }
        out.push(if bytes[i] == b'+' { b' ' } else { bytes[i] });
        i += 1;
    }
    String::from_utf8_lossy(&out).to_string()
}

pub fn html_unescape(s: &str) -> String {
    let mut s = s
        .replace("<![CDATA[", "")
        .replace("]]>", "")
        .replace("&nbsp;", " ")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&apos;", "'");
    // 数字实体 &#123; / &#x1F600;
    let re = regex::Regex::new(r"&#(x[0-9a-fA-F]+|[0-9]+);").unwrap();
    s = re
        .replace_all(&s, |c: &regex::Captures| {
            let raw = &c[1];
            let n = if let Some(hex) = raw.strip_prefix('x') {
                u32::from_str_radix(hex, 16).ok()
            } else {
                raw.parse::<u32>().ok()
            };
            n.and_then(char::from_u32)
                .map(|ch| ch.to_string())
                .unwrap_or_default()
        })
        .into_owned();
    s.replace("&amp;", "&")
}

pub fn strip_tags(html: &str) -> String {
    let html = &html.replace("<![CDATA[", "").replace("]]>", "");
    let block = regex::Regex::new(r"(?is)<(script|style|noscript)[^>]*>.*?</(script|style|noscript)>")
        .unwrap();
    let no_block = block.replace_all(html, " ");
    let tag = regex::Regex::new(r"(?s)<[^>]+>").unwrap();
    let text = tag.replace_all(&no_block, " ");
    let text = html_unescape(&text);
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn decode_body(res: &HttpResult) -> String {
    let label = res.charset.trim().trim_matches('"');
    if let Some(enc) = encoding_rs::Encoding::for_label(label.as_bytes()) {
        let (text, _, _) = enc.decode(&res.body);
        return text.into_owned();
    }
    String::from_utf8_lossy(&res.body).to_string()
}

fn get_text(url: &str, timeout: u64, use_proxy: Option<bool>) -> Result<String, String> {
    let res = http_request("GET", url, &[], None, timeout, use_proxy, MAX_FETCH_BYTES)?;
    if res.status >= 400 {
        return Err(format!("HTTP {}", res.status));
    }
    Ok(decode_body(&res))
}

type SearchHit = (String, String, String);

fn search_ddg(query: &str, limit: usize) -> Result<Vec<SearchHit>, String> {
    let url = format!(
        "https://html.duckduckgo.com/html/?q={}",
        percent_encode(query)
    );
    let page = get_text(&url, 15, Some(true))?;
    Ok(parse_ddg(&page, limit))
}

pub fn parse_ddg(page: &str, limit: usize) -> Vec<SearchHit> {
    let link_re = regex::Regex::new(
        r#"(?s)class="result__a"[^>]*href="([^"]+)"[^>]*>(.*?)</a>"#,
    )
    .unwrap();
    let snip_re =
        regex::Regex::new(r#"(?s)class="result__snippet"[^>]*>(.*?)</a>"#).unwrap();
    let snippets: Vec<String> = snip_re
        .captures_iter(page)
        .map(|c| strip_tags(&c[1]))
        .collect();
    let mut out = Vec::new();
    for c in link_re.captures_iter(page) {
        let mut link = html_unescape(&c[1]);
        if let Some(pos) = link.find("uddg=") {
            link = percent_decode(link[pos + 5..].split('&').next().unwrap_or(""));
        }
        let title = strip_tags(&c[2]);
        if !title.is_empty() && link.starts_with("http") {
            let desc = snippets.get(out.len()).cloned().unwrap_or_default();
            out.push((title, desc, link));
        }
        if out.len() >= limit {
            break;
        }
    }
    out
}

fn search_bing(query: &str, limit: usize) -> Result<Vec<SearchHit>, String> {
    let url = format!(
        "https://cn.bing.com/search?format=rss&q={}",
        percent_encode(query)
    );
    let page = get_text(&url, 15, Some(false))?;
    Ok(parse_bing_rss(&page, limit))
}

pub fn parse_bing_rss(page: &str, limit: usize) -> Vec<SearchHit> {
    let item_re = regex::Regex::new(r"(?s)<item>(.*?)</item>").unwrap();
    let field = |item: &str, name: &str| -> String {
        let re = regex::Regex::new(&format!(r"(?s)<{name}>(.*?)</{name}>")).unwrap();
        re.captures(item)
            .map(|c| strip_tags(&c[1]))
            .unwrap_or_default()
    };
    let mut out = Vec::new();
    for c in item_re.captures_iter(page) {
        let item = &c[1];
        let title = field(item, "title");
        let link = html_unescape(&field(item, "link"));
        let desc = field(item, "description");
        if !title.is_empty() && !link.is_empty() {
            out.push((title, desc, link));
        }
        if out.len() >= limit {
            break;
        }
    }
    out
}

pub fn web_search(query: &str, limit: i64) -> String {
    let query = query.trim();
    if query.is_empty() {
        return "搜索失败: 关键词为空".into();
    }
    if query.chars().count() > 500 {
        return "搜索失败: 关键词过长".into();
    }
    let limit = limit.clamp(1, 10) as usize;
    let mut errors: Vec<String> = Vec::new();
    for (name, results) in [
        ("DuckDuckGo", search_ddg(query, limit)),
        ("必应", search_bing(query, limit)),
    ] {
        match results {
            Ok(hits) if !hits.is_empty() => {
                let mut lines = vec![format!("搜索「{query}」结果（来源：{name}）：")];
                for (i, (title, desc, link)) in hits.iter().enumerate() {
                    lines.push(format!("{}. {title}", i + 1));
                    if !desc.is_empty() {
                        lines.push(format!("   {}", truncate_chars(desc, 200)));
                    }
                    lines.push(format!("   {link}"));
                }
                return lines.join("\n");
            }
            Ok(_) => errors.push(format!("{name}: 无结果")),
            Err(e) => errors.push(format!("{name}: {e}")),
        }
    }
    format!(
        "搜索失败（{}）。如实告诉用户没搜到，不要凭记忆编。",
        errors.join("；")
    )
}

fn resolve_redirect(base: &str, location: &str) -> String {
    let loc = location.trim();
    if loc.starts_with("http://") || loc.starts_with("https://") {
        return loc.to_string();
    }
    let (scheme, rest) = match base.split_once("://") {
        Some(v) => v,
        None => return loc.to_string(),
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    if let Some(stripped) = loc.strip_prefix("//") {
        return format!("{scheme}://{stripped}");
    }
    if loc.starts_with('/') {
        return format!("{scheme}://{authority}{loc}");
    }
    // 相对路径：拼到 base 的目录
    let path = rest[authority.len()..]
        .split(['?', '#'])
        .next()
        .unwrap_or("/");
    let dir = path.rsplit_once('/').map(|(d, _)| d).unwrap_or("");
    format!("{scheme}://{authority}{dir}/{loc}")
}

fn fetch_once(url: &str, use_proxy: bool) -> Result<String, String> {
    let mut current = url.to_string();
    for _ in 0..=5 {
        if let Some(why) = policy::url_block_reason(&current) {
            return Err(format!("重定向目标被拦截: {why}"));
        }
        let res = http_request_no_redirect(
            "GET",
            &current,
            &[],
            None,
            20,
            Some(use_proxy),
            MAX_FETCH_BYTES,
        )?;
        if matches!(res.status, 301 | 302 | 303 | 307 | 308) {
            let location = res
                .headers
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case("location"))
                .map(|(_, v)| v.clone());
            match location {
                Some(loc) => {
                    current = resolve_redirect(&current, &loc);
                    continue;
                }
                None => return Err(format!("HTTP {}", res.status)),
            }
        }
        if res.status >= 400 {
            return Err(format!("HTTP {}", res.status));
        }
        return Ok(strip_tags(&decode_body(&res)));
    }
    Err("重定向次数过多".into())
}

/// 返回 Ok(正文) 或 Err(人话)；SSRF 命中由调用方先查并审计，
/// 这里再查一遍兜底（与 Python 双道一致）。
pub fn web_fetch(url: &str, max_chars: i64) -> Result<String, String> {
    let url = url.trim();
    if url.chars().count() > 2048 {
        return Err("抓取失败: URL 过长".into());
    }
    if let Some(why) = policy::url_block_reason(url) {
        return Err(format!("抓取失败: {why}"));
    }
    let max_chars = max_chars.clamp(500, 20000) as usize;
    let mut last = String::new();
    for use_proxy in [false, true] {
        match fetch_once(url, use_proxy) {
            Ok(text) if !text.is_empty() => {
                return Ok(format!(
                    "页面正文（{url}）：\n{}",
                    truncate_chars(&text, max_chars)
                ));
            }
            Ok(_) => last = "页面无正文".into(),
            Err(e) => last = e,
        }
    }
    Err(format!("抓取失败: {last}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strip_and_unescape() {
        let html = "<html><head><style>x{}</style><script>bad()</script></head>\
                    <body><h1>标题 &amp; 正文</h1><p>第一段&nbsp;第二段</p></body></html>";
        assert_eq!(strip_tags(html), "标题 & 正文 第一段 第二段");
    }

    #[test]
    fn parse_ddg_unwraps_uddg() {
        let page = r##"<a class="result__a" href="//duckduckgo.com/l/?uddg=https%3A%2F%2Fexample.com%2Fa&amp;rut=x">示例 <b>标题</b></a>
                      <a class="result__snippet" href="#">摘要文字</a>"##;
        let hits = parse_ddg(page, 8);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].0, "示例 标题");
        assert_eq!(hits[0].1, "摘要文字");
        assert_eq!(hits[0].2, "https://example.com/a");
    }

    #[test]
    fn parse_bing_rss_items() {
        let page = "<rss><channel><item><title>标题一</title>\
                    <link>https://example.com/1</link>\
                    <description><![CDATA[描述 <b>一</b>]]></description></item>\
                    </channel></rss>";
        let hits = parse_bing_rss(page, 8);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].0, "标题一");
        assert_eq!(hits[0].1, "描述 一");
    }

    #[test]
    fn fetch_blocks_localhost() {
        let err = web_fetch("http://127.0.0.1:8080/x", 6000).unwrap_err();
        assert!(err.starts_with("抓取失败:"));
    }
}
