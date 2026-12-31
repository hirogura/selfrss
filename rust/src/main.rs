// selfrss - Self-hosted RSS Reader (Rust版)
// Node.js/Fastify版 (server/*.js) の移植。DBスキーマ・API・フロント(public/)は互換維持。
use axum::{
    body::Bytes,
    extract::{Path, Query, Request, State},
    http::{header, HeaderMap, HeaderValue, StatusCode},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{delete, get, post, put},
    Json, Router,
};
use rusqlite::{params, Connection};
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tower_http::cors::CorsLayer;
use tower_http::services::ServeDir;

struct AppState {
    db: Mutex<Connection>,
    root: PathBuf,
    version: String,
    service_name: String,
    git_branch: String,
    refreshing: AtomicBool,
    http: reqwest::Client,
}

type Shared = Arc<AppState>;

fn app_root() -> PathBuf {
    if let Ok(r) = std::env::var("SELFRSS_ROOT") {
        if !r.is_empty() {
            return PathBuf::from(r);
        }
    }
    // バイナリは <root>/rust/selfrss に置かれる想定。public/ と package.json が
    // ある親ディレクトリを探す。見つからなければカレントディレクトリ。
    if let Ok(exe) = std::env::current_exe() {
        let mut dir = exe.parent().map(|p| p.to_path_buf());
        for _ in 0..3 {
            if let Some(d) = dir.clone() {
                if d.join("public").is_dir() && d.join("package.json").is_file() {
                    return d;
                }
                dir = d.parent().map(|p| p.to_path_buf());
            }
        }
    }
    std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
}

fn read_version(root: &PathBuf) -> String {
    if let Ok(s) = std::fs::read_to_string(root.join("package.json")) {
        if let Ok(v) = serde_json::from_str::<Value>(&s) {
            if let Some(ver) = v.get("version").and_then(|x| x.as_str()) {
                return ver.to_string();
            }
        }
    }
    env!("CARGO_PKG_VERSION").to_string()
}

fn open_db(root: &PathBuf) -> Connection {
    let db_path = match std::env::var("SELFRSS_DB") {
        Ok(p) if !p.is_empty() => PathBuf::from(p),
        _ => root.join("data").join("selfrss.db"),
    };
    if let Some(parent) = db_path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let conn = Connection::open(&db_path).expect("failed to open database");
    conn.pragma_update(None, "journal_mode", "WAL").ok();
    conn.pragma_update(None, "foreign_keys", "ON").ok();
    // Node版 server/db.js と同一スキーマ（変更禁止）
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS feeds (id INTEGER PRIMARY KEY AUTOINCREMENT, title TEXT NOT NULL, url TEXT UNIQUE NOT NULL, site_url TEXT, folder_id INTEGER, last_fetched_at TEXT, fetch_error TEXT, created_at TEXT DEFAULT (datetime('now')), FOREIGN KEY (folder_id) REFERENCES folders(id) ON DELETE SET NULL);
         CREATE TABLE IF NOT EXISTS folders (id INTEGER PRIMARY KEY AUTOINCREMENT, name TEXT NOT NULL UNIQUE, created_at TEXT DEFAULT (datetime('now')));
         CREATE TABLE IF NOT EXISTS articles (id INTEGER PRIMARY KEY AUTOINCREMENT, feed_id INTEGER NOT NULL, title TEXT NOT NULL, url TEXT NOT NULL, author TEXT, content TEXT, summary TEXT, published_at TEXT, is_read INTEGER DEFAULT 0, is_starred INTEGER DEFAULT 0, fetched_at TEXT DEFAULT (datetime('now')), FOREIGN KEY (feed_id) REFERENCES feeds(id) ON DELETE CASCADE, UNIQUE(feed_id, url));
         CREATE INDEX IF NOT EXISTS idx_articles_feed_id ON articles(feed_id);
         CREATE INDEX IF NOT EXISTS idx_articles_published_at ON articles(published_at DESC);
         CREATE INDEX IF NOT EXISTS idx_articles_is_read ON articles(is_read);",
    )
    .expect("failed to init schema");
    conn
}

// ---------- helpers ----------
fn err_json(code: StatusCode, msg: &str) -> Response {
    (code, Json(json!({ "error": msg }))).into_response()
}

fn parse_body(bytes: &Bytes) -> Value {
    if bytes.is_empty() {
        return json!({});
    }
    serde_json::from_slice(bytes).unwrap_or_else(|_| json!({}))
}

fn body_str(v: &Value, key: &str) -> Option<String> {
    v.get(key).and_then(|x| x.as_str()).map(|s| s.to_string())
}

/// better-sqlite3 の行オブジェクト相当: 列名 -> JSON値
fn rows_to_json(stmt: &mut rusqlite::Statement, params: &[&dyn rusqlite::ToSql]) -> Vec<Value> {
    let col_names: Vec<String> = stmt.column_names().iter().map(|s| s.to_string()).collect();
    let mut rows = match stmt.query(params) {
        Ok(r) => r,
        Err(_) => return vec![],
    };
    let mut out = Vec::new();
    while let Ok(Some(row)) = rows.next() {
        let mut map = Map::new();
        for (i, name) in col_names.iter().enumerate() {
            let val: Value = match row.get_ref(i) {
                Ok(rusqlite::types::ValueRef::Null) => Value::Null,
                Ok(rusqlite::types::ValueRef::Integer(n)) => json!(n),
                Ok(rusqlite::types::ValueRef::Real(f)) => json!(f),
                Ok(rusqlite::types::ValueRef::Text(t)) => {
                    json!(String::from_utf8_lossy(t).into_owned())
                }
                Ok(rusqlite::types::ValueRef::Blob(b)) => {
                    json!(String::from_utf8_lossy(b).into_owned())
                }
                Err(_) => Value::Null,
            };
            map.insert(name.clone(), val);
        }
        out.push(Value::Object(map));
    }
    out
}

fn query_all(state: &Shared, sql: &str, params: &[&dyn rusqlite::ToSql]) -> Vec<Value> {
    let db = state.db.lock().unwrap();
    let result = match db.prepare(sql) {
        Ok(mut stmt) => rows_to_json(&mut stmt, params),
        Err(_) => vec![],
    };
    result
}

fn query_one(state: &Shared, sql: &str, params: &[&dyn rusqlite::ToSql]) -> Option<Value> {
    query_all(state, sql, params).into_iter().next()
}

fn exec(state: &Shared, sql: &str, params: &[&dyn rusqlite::ToSql]) -> rusqlite::Result<usize> {
    let db = state.db.lock().unwrap();
    db.execute(sql, params)
}

fn now_iso() -> String {
    chrono::Utc::now().format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string()
}

// ---------- 文字コード判定 (feed-fetcher.js 移植) ----------
fn decode_with_detection(bytes: &[u8]) -> String {
    for enc in [encoding_rs::EUC_JP, encoding_rs::SHIFT_JIS, encoding_rs::UTF_8] {
        let (text, had_errors) = enc.decode_without_bom_handling(bytes);
        if !had_errors && !text.contains('\u{fffd}') {
            return text.into_owned();
        }
    }
    String::from_utf8_lossy(bytes).into_owned()
}

fn decode_bytes(bytes: &[u8], content_type: &str) -> String {
    let mut encoding = "utf-8".to_string();
    if let Some(pos) = content_type.to_lowercase().find("charset=") {
        let rest = &content_type[pos + 8..];
        let end = rest
            .find(|c: char| c.is_whitespace() || c == ';')
            .unwrap_or(rest.len());
        encoding = rest[..end].trim_matches('"').to_lowercase();
    }
    match encoding.as_str() {
        "euc-jp" => encoding_rs::EUC_JP.decode_without_bom_handling(bytes).0.into_owned(),
        "shift_jis" | "sjis" | "shift-jis" | "windows-31j" => {
            encoding_rs::SHIFT_JIS.decode_without_bom_handling(bytes).0.into_owned()
        }
        "iso-2022-jp" => encoding_rs::ISO_2022_JP
            .decode_without_bom_handling(bytes)
            .0
            .into_owned(),
        _ => {
            let text = String::from_utf8_lossy(bytes).into_owned();
            if text.contains('\u{fffd}') {
                decode_with_detection(bytes)
            } else {
                text
            }
        }
    }
}

// ---------- HTML -> Markdown (turndown 代替: htmd) ----------
fn html_to_md(html: &str) -> Option<String> {
    let converter = htmd::HtmlToMarkdown::builder()
        .options(htmd::options::Options {
            heading_style: htmd::options::HeadingStyle::Atx,
            code_block_style: htmd::options::CodeBlockStyle::Fenced,
            ..Default::default()
        })
        .build();
    converter.convert(html).ok()
}

fn strip_tags(html: &str) -> String {
    // feed-fetcher.js stripTags 相当
    let mut out = String::with_capacity(html.len());
    let mut in_tag = false;
    let mut chars = html.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '<' => in_tag = true,
            '>' => in_tag = false,
            '&' if !in_tag => {
                // &...; を空白に
                let mut entity = String::new();
                let mut closed = false;
                for nc in chars.by_ref() {
                    if nc == ';' {
                        closed = true;
                        break;
                    }
                    entity.push(nc);
                    if entity.len() > 10 {
                        break;
                    }
                }
                if closed {
                    out.push(' ');
                } else {
                    out.push('&');
                    out.push_str(&entity);
                }
            }
            _ if !in_tag => out.push(c),
            _ => {}
        }
    }
    out.trim().to_string()
}

/// 相対URLを絶対URL化してから Markdown 化する（Readability は絶対化するため）
fn absolutize(html: &str, base_url: &str) -> String {
    let base = match url::Url::parse(base_url) {
        Ok(b) => b,
        Err(_) => return html.to_string(),
    };
    let mut out = String::with_capacity(html.len());
    let lower = html.to_lowercase();
    let mut i = 0usize;
    let bytes = html.as_bytes();
    while i < html.len() {
        // href=" / src=" / href=' / src=' を探す
        let rest_lower = &lower[i..];
        let mut found: Option<(usize, usize, char)> = None; // (attr_start, value_start, quote)
        for attr in ["href=", "src="] {
            if let Some(p) = rest_lower.find(attr) {
                let vs = i + p + attr.len();
                if vs < html.len() && (bytes[vs] == b'"' || bytes[vs] == b'\'') {
                    let cand = (i + p, vs + 1, bytes[vs] as char);
                    if found.map(|f| cand.0 < f.0).unwrap_or(true) {
                        found = Some(cand);
                    }
                }
            }
        }
        match found {
            None => {
                out.push_str(&html[i..]);
                break;
            }
            Some((_, value_start, quote)) => {
                out.push_str(&html[i..value_start]);
                let rest = &html[value_start..];
                match rest.find(quote) {
                    Some(end) => {
                        let val = &rest[..end];
                        let resolved = if val.starts_with("http://")
                            || val.starts_with("https://")
                            || val.starts_with("data:")
                            || val.starts_with('#')
                            || val.starts_with("mailto:")
                        {
                            val.to_string()
                        } else {
                            base.join(val).map(|u| u.to_string()).unwrap_or_else(|_| val.to_string())
                        };
                        out.push_str(&resolved);
                        i = value_start + end;
                    }
                    None => {
                        out.push_str(rest);
                        break;
                    }
                }
            }
        }
    }
    out
}

/// 不要要素の除去（script/style/iframe/ins 等と広告系クラス・ID）
fn remove_unwanted(html: &str) -> String {
    let doc = scraper::Html::parse_fragment(html);
    // 除去対象ノードの outer HTML を集めて文字列置換で消す
    let selectors = [
        "script", "style", "iframe", "ins", "noscript",
        ".adsbygoogle", ".google-user-ad", ".related-articles",
        "[id*=\"Google_\"]", "[id*=\"div-gpt-ad\"]", "[id^=\"ldblog_related_articles\"]",
        "[class*=\"google-2ad\"]", "h1.title",
    ];
    let mut out = html.to_string();
    for sel_str in selectors {
        if let Ok(sel) = scraper::Selector::parse(sel_str) {
            for el in doc.select(&sel) {
                let outer = el.html();
                if !outer.is_empty() {
                    out = out.replace(&outer, "");
                }
            }
        }
    }
    out
}

fn element_text_len(html: &str) -> usize {
    let doc = scraper::Html::parse_fragment(html);
    doc.root_element().text().collect::<String>().trim().chars().count()
}

/// 本文抽出 (feed-fetcher.js extractContent 移植)
/// GIGAZINE / livedoor Blog の特例はセレクタ抽出、通常は dom_smoothie (Readability 移植)
fn extract_content(html: &str, base_url: &str) -> Option<String> {
    let doc = scraper::Html::parse_document(html);
    let host = url::Url::parse(base_url)
        .map(|u| u.host_str().unwrap_or("").to_string())
        .unwrap_or_default();

    let select_html = |sel_str: &str| -> Option<String> {
        let sel = scraper::Selector::parse(sel_str).ok()?;
        doc.select(&sel).next().map(|el| el.inner_html())
    };
    let select_exists = |sel_str: &str| -> bool {
        scraper::Selector::parse(sel_str)
            .map(|sel| doc.select(&sel).next().is_some())
            .unwrap_or(false)
    };

    // GIGAZINE 特例
    if host == "gigazine.net" || host.ends_with(".gigazine.net") {
        if let Some(cnt) = select_html("#article .cntimage") {
            if element_text_len(&cnt) > 200 {
                let cleaned = remove_unwanted(&cnt);
                if let Some(md) = html_to_md(&absolutize(&cleaned, base_url)) {
                    let md = md.trim().to_string();
                    if md.chars().count() > 200 {
                        return Some(md);
                    }
                }
            }
        }
    }

    // livedoor Blog 特例（テンプレート構造で判定）
    {
        let inner_has_more = select_exists(".article-body-inner .article-body-more");
        let body_html: Option<String> = if inner_has_more {
            select_html(".article-body-inner")
        } else if select_exists(".ently_text") && select_exists(".article-body-more") {
            match (select_html(".ently_text"), select_html(".article-body-more")) {
                (Some(a), Some(b)) => Some(format!("<div>{}</div><div>{}</div>", a, b)),
                _ => None,
            }
        } else {
            None
        };
        if let Some(body) = body_html {
            if element_text_len(&body) > 200 {
                // [class^="ad"] 相当も含め除去
                let mut cleaned = remove_unwanted(&body);
                if let Ok(sel) = scraper::Selector::parse("[class^=\"ad\"]") {
                    let frag = scraper::Html::parse_fragment(&body);
                    for el in frag.select(&sel) {
                        cleaned = cleaned.replace(&el.html(), "");
                    }
                }
                if let Some(md) = html_to_md(&absolutize(&cleaned, base_url)) {
                    let md = md.trim().to_string();
                    if md.chars().count() > 200 {
                        return Some(md);
                    }
                }
            }
        }
    }

    // 通常: Readability 相当 (dom_smoothie)
    let mut readability = dom_smoothie::Readability::new(html, Some(base_url), None).ok()?;
    let article = readability.parse().ok()?;
    if article.content.trim().is_empty() {
        return None;
    }
    html_to_md(&absolutize(&article.content, base_url))
}

async fn fetch_full_text(state: &Shared, url: &str) -> Option<String> {
    let res = state
        .http
        .get(url)
        .header("User-Agent", "Mozilla/5.0 (compatible; selfrss/1.0)")
        .timeout(Duration::from_secs(10))
        .send()
        .await
        .ok()?;
    if !res.status().is_success() {
        return None;
    }
    let content_type = res
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    if !content_type.contains("text/html") && !content_type.contains("application/xhtml") {
        return None;
    }
    let bytes = res.bytes().await.ok()?;
    let html = decode_bytes(&bytes, &content_type);
    extract_content(&html, url)
}

// ---------- フィード取得 (feed-fetcher.js 移植) ----------
struct FeedItem {
    title: String,
    url: String,
    author: Option<String>,
    content: Option<String>,
    summary: String,
    published_at: String,
}

async fn fetch_feed(state: &Shared, feed_id: i64) -> Value {
    let feed = query_one(state, "SELECT * FROM feeds WHERE id = ?", params![feed_id]);
    let feed = match feed {
        Some(f) => f,
        None => return json!({ "added": 0, "error": "Feed not found" }),
    };
    let feed_url = feed["url"].as_str().unwrap_or("").to_string();
    let old_title = feed["title"].as_str().unwrap_or("").to_string();
    let old_site = feed["site_url"].as_str().map(|s| s.to_string());

    let result: Result<(String, Option<String>, Vec<FeedItem>), String> = async {
        let res = state
            .http
            .get(&feed_url)
            .header("User-Agent", "selfrss/1.0")
            .timeout(Duration::from_secs(15))
            .send()
            .await
            .map_err(|e| e.to_string())?;
        if !res.status().is_success() {
            return Err(format!("HTTP {}", res.status().as_u16()));
        }
        let content_type = res
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_string();
        let bytes = res.bytes().await.map_err(|e| e.to_string())?;
        let xml = decode_bytes(&bytes, &content_type);
        let parsed = feed_rs::parser::parse(xml.as_bytes()).map_err(|e| e.to_string())?;
        let title = parsed
            .title
            .as_ref()
            .map(|t| t.content.clone())
            .filter(|t| !t.is_empty())
            .unwrap_or_else(|| old_title.clone());
        let site_url = parsed
            .links
            .first()
            .map(|l| l.href.clone())
            .or_else(|| old_site.clone());
        let mut items = Vec::new();
        for entry in parsed.entries.iter().take(30) {
            let url = entry
                .links
                .first()
                .map(|l| l.href.clone())
                .filter(|u| !u.is_empty())
                .unwrap_or_else(|| entry.id.clone());
            if url.is_empty() {
                continue;
            }
            let raw_content = entry
                .content
                .as_ref()
                .and_then(|c| c.body.clone())
                .filter(|s| !s.trim().is_empty());
            let raw_summary = entry
                .summary
                .as_ref()
                .map(|s| s.content.clone())
                .filter(|s| !s.trim().is_empty());
            // content:encoded / content / description の優先順位
            let mut content: Option<String> = None;
            if let Some(rc) = &raw_content {
                content = html_to_md(rc);
            }
            if content.as_deref().map(|c| c.trim().is_empty()).unwrap_or(true) {
                if let Some(rs) = &raw_summary {
                    content = html_to_md(rs);
                }
            }
            let summary_src = raw_summary.clone().or_else(|| raw_content.clone()).unwrap_or_default();
            let summary: String = strip_tags(&summary_src).chars().take(500).collect();
            let published_at = entry
                .published
                .or(entry.updated)
                .map(|d| d.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string())
                .unwrap_or_else(now_iso);
            items.push(FeedItem {
                title: entry
                    .title
                    .as_ref()
                    .map(|t| t.content.clone())
                    .filter(|t| !t.is_empty())
                    .unwrap_or_else(|| "Untitled".to_string()),
                url,
                author: entry.authors.first().map(|a| a.name.clone()),
                content,
                summary,
                published_at,
            });
        }
        Ok((title, site_url, items))
    }
    .await;

    match result {
        Err(msg) => {
            let _ = exec(
                state,
                "UPDATE feeds SET fetch_error = ?, last_fetched_at = datetime('now') WHERE id = ?",
                params![msg, feed_id],
            );
            json!({ "added": 0, "error": msg })
        }
        Ok((title, site_url, items)) => {
            let _ = exec(
                state,
                "UPDATE feeds SET title = ?, site_url = ?, last_fetched_at = datetime('now'), fetch_error = NULL WHERE id = ?",
                params![title, site_url, feed_id],
            );
            let total = items.len();
            // processItems: 並行3件ずつ、短い/途切れた本文は全文取得
            let mut added = 0usize;
            for batch in items.chunks(3) {
                let mut handles = Vec::new();
                for item in batch {
                    let st = state.clone();
                    let url = item.url.clone();
                    let mut content = item.content.clone();
                    handles.push(tokio::spawn(async move {
                        let truncated = content.as_ref().map(|c| {
                            let tail: String = c.chars().rev().take(200).collect::<String>()
                                .chars().rev().collect();
                            tail.contains("続きを読む") || tail.contains("続きはこちら")
                        }).unwrap_or(false);
                        if content.as_deref().map(|c| c.chars().count() < 1000).unwrap_or(true)
                            || truncated
                        {
                            if let Some(full) = fetch_full_text(&st, &url).await {
                                if full.chars().count()
                                    > content.as_deref().map(|c| c.chars().count()).unwrap_or(0)
                                {
                                    content = Some(full);
                                }
                            }
                        }
                        content
                    }));
                }
                let mut contents = Vec::new();
                for h in handles {
                    contents.push(h.await.ok().flatten());
                }
                for (item, content) in batch.iter().zip(contents.into_iter()) {
                    if let Ok(changes) = exec(
                        state,
                        "INSERT OR IGNORE INTO articles (feed_id, title, url, author, content, summary, published_at) VALUES (?, ?, ?, ?, ?, ?, ?)",
                        params![feed_id, item.title, item.url, item.author, content, item.summary, item.published_at],
                    ) {
                        if changes > 0 {
                            added += 1;
                        }
                    }
                }
            }
            json!({ "added": added, "total": total })
        }
    }
}

async fn fetch_all_feeds(state: &Shared) -> Value {
    if state.refreshing.swap(true, Ordering::SeqCst) {
        return json!({ "error": "Refresh already in progress" });
    }
    let feeds = query_all(state, "SELECT id FROM feeds", &[]);
    let ids: Vec<i64> = feeds.iter().filter_map(|f| f["id"].as_i64()).collect();
    let mut results = Vec::new();
    for batch in ids.chunks(3) {
        let mut handles = Vec::new();
        for id in batch {
            let st = state.clone();
            let fid = *id;
            handles.push(tokio::spawn(async move {
                let mut r = fetch_feed(&st, fid).await;
                if let Value::Object(ref mut m) = r {
                    m.insert("feedId".to_string(), json!(fid));
                }
                r
            }));
        }
        for h in handles {
            if let Ok(r) = h.await {
                results.push(r);
            }
        }
    }
    state.refreshing.store(false, Ordering::SeqCst);
    Value::Array(results)
}

// ---------- フィード自動検出 / OPML / お気に入り (routes.js 移植) ----------
async fn discover_feeds(state: &Shared, site_url: &str) -> Vec<Value> {
    let mut base = site_url.trim_end_matches('/').to_string();
    if !base.starts_with("http://") && !base.starts_with("https://") {
        base = format!("https://{}", base);
    }
    let res = match state
        .http
        .get(&base)
        .header("User-Agent", "Mozilla/5.0 (compatible; selfrss/1.0)")
        .timeout(Duration::from_secs(10))
        .send()
        .await
    {
        Ok(r) if r.status().is_success() => r,
        _ => return vec![],
    };
    let content_type = res
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    if !content_type.contains("text/html") {
        return vec![];
    }
    let final_url = res.url().to_string();
    let bytes = match res.bytes().await {
        Ok(b) => b,
        Err(_) => return vec![],
    };
    let html = decode_bytes(&bytes, &content_type);
    let doc = scraper::Html::parse_document(&html);
    let mut feeds: Vec<Value> = Vec::new();
    for sel_str in ["link[type*=\"rss\"]", "link[type*=\"atom+xml\"]", "link[type*=\"feed\"]"] {
        if let Ok(sel) = scraper::Selector::parse(sel_str) {
            for el in doc.select(&sel) {
                if let Some(href) = el.value().attr("href") {
                    let feed_url = match url::Url::parse(&final_url)
                        .and_then(|b| b.join(href))
                    {
                        Ok(u) => u.to_string(),
                        Err(_) => continue,
                    };
                    if !feeds.iter().any(|f| f["url"].as_str() == Some(&feed_url)) {
                        feeds.push(json!({
                            "url": feed_url,
                            "title": el.value().attr("title").unwrap_or("")
                        }));
                    }
                }
            }
        }
    }
    feeds
}

fn escape_xml(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

fn get_attr(tag: &str, name: &str) -> Option<String> {
    let lower = tag.to_lowercase();
    let name_lower = name.to_lowercase();
    let mut search_from = 0usize;
    loop {
        let pos = lower[search_from..].find(&name_lower)? + search_from;
        // 属性名の直前が空白であること（部分一致回避）
        let before_ok = pos == 0
            || lower.as_bytes()[pos - 1].is_ascii_whitespace();
        let after = pos + name_lower.len();
        let rest = &tag[after..];
        let rest_trim = rest.trim_start();
        if before_ok && rest_trim.starts_with('=') {
            let v = rest_trim[1..].trim_start();
            if v.starts_with('"') || v.starts_with('\'') {
                let quote = v.chars().next().unwrap();
                if let Some(end) = v[1..].find(quote) {
                    let raw = &v[1..1 + end];
                    return Some(
                        raw.replace("&amp;", "&")
                            .replace("&lt;", "<")
                            .replace("&gt;", ">")
                            .replace("&quot;", "\"")
                            .replace("&#39;", "'")
                            .replace("&apos;", "'"),
                    );
                }
            }
            return None;
        }
        search_from = pos + name_lower.len();
        if search_from >= lower.len() {
            return None;
        }
    }
}

struct OpmlFeed {
    title: String,
    url: String,
    site_url: Option<String>,
    folder: Option<String>,
}

fn parse_opml(xml: &str) -> Vec<OpmlFeed> {
    let mut feeds = Vec::new();
    let mut current_folder: Option<String> = None;
    let lower = xml.to_lowercase();
    let mut i = 0usize;
    while i < xml.len() {
        let next_open = lower[i..].find("<outline").map(|p| i + p);
        let next_close = lower[i..].find("</outline>").map(|p| i + p);
        let (pos, is_close) = match (next_open, next_close) {
            (Some(o), Some(c)) => if o < c { (o, false) } else { (c, true) },
            (Some(o), None) => (o, false),
            (None, Some(c)) => (c, true),
            (None, None) => break,
        };
        if is_close {
            current_folder = None;
            i = pos + "</outline>".len();
            continue;
        }
        // タグ終端 '>' を探す（属性値内の > は考慮しない簡易版、Node版正規表現と同等）
        let tag_end = match xml[pos..].find('>') {
            Some(e) => pos + e,
            None => break,
        };
        let tag = &xml[pos..=tag_end];
        let self_closing = tag.trim_end_matches('>').trim_end().ends_with('/');
        let xml_url = get_attr(tag, "xmlUrl");
        let text = get_attr(tag, "text")
            .or_else(|| get_attr(tag, "title"))
            .unwrap_or_default();
        if let Some(url) = xml_url {
            feeds.push(OpmlFeed {
                title: get_attr(tag, "title").unwrap_or_else(|| text.clone()),
                url,
                site_url: get_attr(tag, "htmlUrl"),
                folder: current_folder.clone(),
            });
        } else if !self_closing {
            current_folder = Some(text);
        }
        i = tag_end + 1;
    }
    feeds
}

struct Favorite {
    url: String,
    feed: String,
    title: String,
    published_at: String,
}

fn parse_favorites(text: &str) -> Vec<Favorite> {
    let mut entries = Vec::new();
    let mut current: Option<Favorite> = None;
    for raw_line in text.split('\n') {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let (key, value) = match line.split_once(':') {
            Some((k, v)) if k.chars().all(|c| c.is_ascii_alphabetic()) && !k.is_empty() => {
                (k.to_uppercase(), v.trim().to_string())
            }
            _ => continue,
        };
        if key == "URL" {
            if let Some(c) = current.take() {
                entries.push(c);
            }
            current = Some(Favorite {
                url: value,
                feed: String::new(),
                title: String::new(),
                published_at: String::new(),
            });
        } else if let Some(c) = current.as_mut() {
            match key.as_str() {
                "FEED" => c.feed = value,
                "TITLE" => c.title = value,
                "DATE" => c.published_at = value,
                _ => {}
            }
        }
    }
    if let Some(c) = current {
        entries.push(c);
    }
    entries
}

// ---------- 管理系 ----------
fn restart_service(state: &Shared) {
    let name = state.service_name.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(800)).await;
        let _ = tokio::process::Command::new("systemctl")
            .args(["restart", &name])
            .output()
            .await;
    });
}

async fn sh(state: &Shared, cmd: &str, args: &[&str]) -> Result<String, String> {
    let out = tokio::time::timeout(
        Duration::from_secs(600),
        tokio::process::Command::new(cmd)
            .args(args)
            .current_dir(&state.root)
            .output(),
    )
    .await
    .map_err(|_| "command timeout".to_string())?
    .map_err(|e| e.to_string())?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    } else {
        let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
        Err(if err.is_empty() {
            format!("{} exited with {}", cmd, out.status)
        } else {
            err
        })
    }
}

// ---------- ルート ----------
async fn api_version(State(st): State<Shared>) -> Response {
    Json(json!({ "version": st.version })).into_response()
}

async fn api_admin_restart(State(st): State<Shared>) -> Response {
    restart_service(&st);
    Json(json!({ "ok": true })).into_response()
}

async fn api_admin_update(State(st): State<Shared>) -> Response {
    let branch = st.git_branch.clone();
    let result: Result<Value, String> = async {
        sh(&st, "git", &["fetch", "origin", &branch]).await?;
        let local = sh(&st, "git", &["rev-parse", "HEAD"]).await?.trim().to_string();
        let remote_ref = format!("origin/{}", branch);
        let remote = sh(&st, "git", &["rev-parse", &remote_ref]).await?.trim().to_string();
        if local == remote {
            return Ok(json!({ "ok": true, "updated": false, "message": "すでに最新版です" }));
        }
        sh(&st, "git", &["reset", "--hard", &remote_ref]).await?;
        let changed = sh(&st, "git", &["diff", "--name-only", &local, &remote]).await?;
        let changed: Vec<&str> = changed.split('\n').collect();
        // Rust版: バイナリ(rust/selfrss)もリポジトリに含まれるため npm install は不要。
        // 実行中バイナリが置き換わった場合は実行権限を念のため付与する。
        let mut deps_updated = false;
        if changed.contains(&"rust/selfrss") {
            deps_updated = true;
            let bin = st.root.join("rust").join("selfrss");
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755));
            }
        }
        restart_service(&st);
        Ok(json!({
            "ok": true, "updated": true,
            "message": format!("アップデート完了{}。サービスを再起動します",
                if deps_updated { "（バイナリも更新）" } else { "" })
        }))
    }
    .await;
    match result {
        Ok(v) => Json(v).into_response(),
        Err(e) => err_json(StatusCode::INTERNAL_SERVER_ERROR, &e),
    }
}

async fn api_opml_import(State(st): State<Shared>, body: Bytes) -> Response {
    let v = parse_body(&body);
    let opml = match body_str(&v, "opml") {
        Some(o) if !o.is_empty() => o,
        _ => return err_json(StatusCode::BAD_REQUEST, "OPML content required"),
    };
    let feeds = parse_opml(&opml);
    if feeds.is_empty() {
        return err_json(StatusCode::BAD_REQUEST, "No feeds found in OPML");
    }
    let mut imported = 0;
    let mut skipped = 0;
    let mut folder_map: HashMap<String, i64> = HashMap::new();
    for feed in &feeds {
        let mut folder_id: Option<i64> = None;
        if let Some(folder) = &feed.folder {
            if let Some(id) = folder_map.get(folder) {
                folder_id = Some(*id);
            } else if let Some(existing) =
                query_one(&st, "SELECT id FROM folders WHERE name = ?", params![folder])
            {
                let id = existing["id"].as_i64().unwrap_or(0);
                folder_map.insert(folder.clone(), id);
                folder_id = Some(id);
            } else {
                let db = st.db.lock().unwrap();
                if db.execute("INSERT INTO folders (name) VALUES (?)", params![folder]).is_ok() {
                    let id = db.last_insert_rowid();
                    folder_map.insert(folder.clone(), id);
                    folder_id = Some(id);
                }
            }
        }
        if query_one(&st, "SELECT id FROM feeds WHERE url = ?", params![feed.url]).is_some() {
            skipped += 1;
            continue;
        }
        if exec(
            &st,
            "INSERT INTO feeds (title, url, site_url, folder_id) VALUES (?, ?, ?, ?)",
            params![feed.title, feed.url, feed.site_url, folder_id],
        )
        .is_ok()
        {
            imported += 1;
        }
    }
    let total = feeds.len();
    let st2 = st.clone();
    tokio::spawn(async move {
        fetch_all_feeds(&st2).await;
    });
    Json(json!({ "imported": imported, "skipped": skipped, "total": total })).into_response()
}

async fn api_feeds_discover(State(st): State<Shared>, body: Bytes) -> Response {
    let v = parse_body(&body);
    let url = match body_str(&v, "url") {
        Some(u) if !u.is_empty() => u,
        _ => return err_json(StatusCode::BAD_REQUEST, "URL required"),
    };
    Json(json!({ "feeds": discover_feeds(&st, &url).await })).into_response()
}

async fn api_feeds_list(State(st): State<Shared>) -> Response {
    let rows = query_all(
        &st,
        "SELECT f.*, COUNT(a.id) as article_count, SUM(CASE WHEN a.is_read = 0 THEN 1 ELSE 0 END) as unread_count, fl.name as folder_name FROM feeds f LEFT JOIN articles a ON a.feed_id = f.id LEFT JOIN folders fl ON fl.id = f.folder_id GROUP BY f.id ORDER BY fl.name, f.title",
        &[],
    );
    Json(Value::Array(rows)).into_response()
}

async fn api_feeds_create(State(st): State<Shared>, body: Bytes) -> Response {
    let v = parse_body(&body);
    let url = match body_str(&v, "url") {
        Some(u) if !u.is_empty() => u,
        _ => return err_json(StatusCode::BAD_REQUEST, "URL required"),
    };
    if query_one(&st, "SELECT id FROM feeds WHERE url = ?", params![url]).is_some() {
        return err_json(StatusCode::CONFLICT, "Feed already exists");
    }
    let folder_id = v.get("folder_id").and_then(|x| x.as_i64());
    let id = {
        let db = st.db.lock().unwrap();
        match db.execute(
            "INSERT INTO feeds (title, url, site_url, folder_id) VALUES (?, ?, ?, ?)",
            params![url, url, Option::<String>::None, folder_id],
        ) {
            Ok(_) => db.last_insert_rowid(),
            Err(e) => return err_json(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()),
        }
    };
    let st2 = st.clone();
    tokio::spawn(async move {
        fetch_feed(&st2, id).await;
    });
    Json(json!({ "id": id })).into_response()
}

async fn api_feeds_delete(State(st): State<Shared>, Path(id): Path<String>) -> Response {
    let _ = exec(&st, "DELETE FROM feeds WHERE id = ?", params![id]);
    Json(json!({ "ok": true })).into_response()
}

async fn api_feeds_update(
    State(st): State<Shared>,
    Path(id): Path<String>,
    body: Bytes,
) -> Response {
    let v = parse_body(&body);
    if let Some(title) = body_str(&v, "title") {
        if !title.is_empty() {
            let _ = exec(&st, "UPDATE feeds SET title = ? WHERE id = ?", params![title, id]);
        }
    }
    if let Some(folder_id) = v.get("folder_id") {
        let fid: Option<i64> = folder_id.as_i64();
        let _ = exec(&st, "UPDATE feeds SET folder_id = ? WHERE id = ?", params![fid, id]);
    }
    Json(json!({ "ok": true })).into_response()
}

async fn api_feed_refresh(State(st): State<Shared>, Path(id): Path<String>) -> Response {
    let fid: i64 = id.parse().unwrap_or(0);
    Json(fetch_feed(&st, fid).await).into_response()
}

async fn api_feeds_refresh_all(State(st): State<Shared>) -> Response {
    Json(fetch_all_feeds(&st).await).into_response()
}

async fn api_folders_list(State(st): State<Shared>) -> Response {
    Json(Value::Array(query_all(&st, "SELECT * FROM folders ORDER BY name", &[]))).into_response()
}

async fn api_folders_create(State(st): State<Shared>, body: Bytes) -> Response {
    let v = parse_body(&body);
    let name = match body_str(&v, "name") {
        Some(n) if !n.is_empty() => n,
        _ => return err_json(StatusCode::BAD_REQUEST, "Name required"),
    };
    let db = st.db.lock().unwrap();
    match db.execute("INSERT INTO folders (name) VALUES (?)", params![name]) {
        Ok(_) => Json(json!({ "id": db.last_insert_rowid() })).into_response(),
        Err(_) => err_json(StatusCode::CONFLICT, "Folder already exists"),
    }
}

async fn api_folders_delete(State(st): State<Shared>, Path(id): Path<String>) -> Response {
    let _ = exec(&st, "DELETE FROM folders WHERE id = ?", params![id]);
    Json(json!({ "ok": true })).into_response()
}

async fn api_folders_update(
    State(st): State<Shared>,
    Path(id): Path<String>,
    body: Bytes,
) -> Response {
    let v = parse_body(&body);
    let name = match body_str(&v, "name") {
        Some(n) if !n.is_empty() => n,
        _ => return err_json(StatusCode::BAD_REQUEST, "Name required"),
    };
    match exec(&st, "UPDATE folders SET name = ? WHERE id = ?", params![name, id]) {
        Ok(0) => err_json(StatusCode::NOT_FOUND, "Folder not found"),
        Ok(_) => Json(json!({ "ok": true })).into_response(),
        Err(_) => err_json(StatusCode::CONFLICT, "Folder already exists"),
    }
}

async fn api_articles_list(
    State(st): State<Shared>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let mut limit: i64 = q.get("limit").and_then(|s| s.parse().ok()).unwrap_or(100);
    if limit < 1 {
        limit = 100;
    }
    if limit > 500 {
        limit = 500;
    }
    let mut offset: i64 = q.get("offset").and_then(|s| s.parse().ok()).unwrap_or(0);
    if offset < 0 {
        offset = 0;
    }
    let mut where_clauses: Vec<&str> = Vec::new();
    let mut param_values: Vec<String> = Vec::new();
    if let Some(feed_id) = q.get("feed_id").filter(|s| !s.is_empty()) {
        where_clauses.push("a.feed_id = ?");
        param_values.push(feed_id.clone());
    }
    if let Some(folder_id) = q.get("folder_id").filter(|s| !s.is_empty()) {
        where_clauses.push("f.folder_id = ?");
        param_values.push(folder_id.clone());
    }
    if q.get("starred").map(|s| s.as_str()) == Some("1") {
        where_clauses.push("a.is_starred = 1");
    }
    if q.get("unread").map(|s| s.as_str()) == Some("1") {
        where_clauses.push("a.is_read = 0");
    }
    if let Some(search) = q.get("search").filter(|s| !s.is_empty()) {
        where_clauses.push("(a.title LIKE ? OR a.summary LIKE ?)");
        param_values.push(format!("%{}%", search));
        param_values.push(format!("%{}%", search));
    }
    let wc = if where_clauses.is_empty() {
        String::new()
    } else {
        format!("WHERE {}", where_clauses.join(" AND "))
    };
    let articles = {
        let db = st.db.lock().unwrap();
        let sql = format!(
            "SELECT a.*, f.title as feed_title, f.site_url as feed_site_url FROM articles a JOIN feeds f ON f.id = a.feed_id {} ORDER BY a.published_at DESC LIMIT ? OFFSET ?",
            wc
        );
        let mut stmt = db.prepare(&sql).unwrap();
        let mut params_dyn: Vec<&dyn rusqlite::ToSql> =
            param_values.iter().map(|s| s as &dyn rusqlite::ToSql).collect();
        params_dyn.push(&limit);
        params_dyn.push(&offset);
        rows_to_json(&mut stmt, &params_dyn)
    };
    let total = {
        let db = st.db.lock().unwrap();
        let sql = format!(
            "SELECT COUNT(*) as total FROM articles a JOIN feeds f ON f.id = a.feed_id {}",
            wc
        );
        let mut stmt = db.prepare(&sql).unwrap();
        let params_dyn: Vec<&dyn rusqlite::ToSql> =
            param_values.iter().map(|s| s as &dyn rusqlite::ToSql).collect();
        let rows = rows_to_json(&mut stmt, &params_dyn);
        rows.first().and_then(|r| r["total"].as_i64()).unwrap_or(0)
    };
    Json(json!({ "articles": articles, "total": total })).into_response()
}

async fn api_article_get(State(st): State<Shared>, Path(id): Path<String>) -> Response {
    match query_one(
        &st,
        "SELECT a.*, f.title as feed_title, f.site_url as feed_site_url FROM articles a JOIN feeds f ON f.id = a.feed_id WHERE a.id = ?",
        params![id],
    ) {
        Some(a) => Json(a).into_response(),
        None => err_json(StatusCode::NOT_FOUND, "Not found"),
    }
}

async fn api_article_refetch(State(st): State<Shared>, Path(id): Path<String>) -> Response {
    let article = query_one(
        &st,
        "SELECT id, url, content FROM articles WHERE id = ?",
        params![id],
    );
    let article = match article {
        Some(a) => a,
        None => return err_json(StatusCode::NOT_FOUND, "記事が見つかりません"),
    };
    let url = article["url"].as_str().unwrap_or("").to_string();
    let aid = article["id"].as_i64().unwrap_or(0);
    match fetch_full_text(&st, &url).await {
        Some(full) => {
            let len = full.chars().count();
            let _ = exec(&st, "UPDATE articles SET content = ? WHERE id = ?", params![full, aid]);
            Json(json!({ "ok": true, "length": len })).into_response()
        }
        None => err_json(StatusCode::BAD_GATEWAY, "本文を取得できませんでした"),
    }
}

macro_rules! simple_update {
    ($name:ident, $sql:expr) => {
        async fn $name(State(st): State<Shared>, Path(id): Path<String>) -> Response {
            let _ = exec(&st, $sql, params![id]);
            Json(json!({ "ok": true })).into_response()
        }
    };
}
simple_update!(api_article_read, "UPDATE articles SET is_read = 1 WHERE id = ?");
simple_update!(api_article_unread, "UPDATE articles SET is_read = 0 WHERE id = ?");
simple_update!(api_article_star, "UPDATE articles SET is_starred = 1 WHERE id = ?");
simple_update!(api_article_unstar, "UPDATE articles SET is_starred = 0 WHERE id = ?");
simple_update!(api_feed_mark_all_read, "UPDATE articles SET is_read = 1 WHERE feed_id = ?");

async fn api_mark_all_read(State(st): State<Shared>) -> Response {
    let _ = exec(&st, "UPDATE articles SET is_read = 1", &[]);
    Json(json!({ "ok": true })).into_response()
}

async fn api_stats(State(st): State<Shared>) -> Response {
    let count = |sql: &str| -> i64 {
        query_one(&st, sql, &[])
            .and_then(|r| r["c"].as_i64())
            .unwrap_or(0)
    };
    Json(json!({
        "total": count("SELECT COUNT(*) as c FROM articles"),
        "unread": count("SELECT COUNT(*) as c FROM articles WHERE is_read = 0"),
        "feeds": count("SELECT COUNT(*) as c FROM feeds"),
        "starred": count("SELECT COUNT(*) as c FROM articles WHERE is_starred = 1"),
    }))
    .into_response()
}

async fn api_opml_export(State(st): State<Shared>) -> Response {
    let feeds = query_all(
        &st,
        "SELECT f.title, f.url, f.site_url, fl.name as folder_name FROM feeds f LEFT JOIN folders fl ON fl.id = f.folder_id ORDER BY fl.name, f.title",
        &[],
    );
    let date_created = chrono::Utc::now().format("%a, %d %b %Y %H:%M:%S GMT").to_string();
    let mut opml = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<opml version=\"2.0\">\n  <head>\n    <title>selfrss</title>\n    <dateCreated>{}</dateCreated>\n  </head>\n  <body>\n",
        date_created
    );
    // Node版は grouped オブジェクトの挿入順（クエリ順）で出力
    let mut groups: Vec<(String, Vec<Value>)> = Vec::new();
    for f in feeds {
        let key = f["folder_name"].as_str().unwrap_or("Uncategorized").to_string();
        if let Some(g) = groups.iter_mut().find(|g| g.0 == key) {
            g.1.push(f);
        } else {
            groups.push((key, vec![f]));
        }
    }
    for (folder, items) in &groups {
        opml.push_str(&format!("    <outline text=\"{}\">\n", escape_xml(folder)));
        for f in items {
            let site = f["site_url"].as_str().map(|s| {
                format!(" htmlUrl=\"{}\"", escape_xml(s))
            }).unwrap_or_default();
            opml.push_str(&format!(
                "      <outline text=\"{}\" type=\"rss\" xmlUrl=\"{}\"{}/>\n",
                escape_xml(f["title"].as_str().unwrap_or("")),
                escape_xml(f["url"].as_str().unwrap_or("")),
                site
            ));
        }
        opml.push_str("    </outline>\n");
    }
    opml.push_str("  </body>\n</opml>");
    let date_str = chrono::Utc::now().format("%Y-%m-%d").to_string();
    let mut headers = HeaderMap::new();
    headers.insert(header::CONTENT_TYPE, HeaderValue::from_static("application/xml; charset=utf-8"));
    headers.insert(
        header::CONTENT_DISPOSITION,
        HeaderValue::from_str(&format!(
            "attachment; filename=\"selfrss-export-{}.opml\"",
            date_str
        ))
        .unwrap(),
    );
    (headers, opml).into_response()
}

async fn api_favorites_export(State(st): State<Shared>) -> Response {
    let rows = query_all(
        &st,
        "SELECT a.title, a.url, a.published_at, f.url as feed_url FROM articles a JOIN feeds f ON f.id = a.feed_id WHERE a.is_starred = 1 ORDER BY a.published_at DESC",
        &[],
    );
    let mut text = format!(
        "# selfrss favorites\n# exported: {}\n# total: {}\n\n",
        now_iso(),
        rows.len()
    );
    for r in &rows {
        text.push_str(&format!("URL: {}\n", r["url"].as_str().unwrap_or("")));
        text.push_str(&format!("FEED: {}\n", r["feed_url"].as_str().unwrap_or("")));
        text.push_str(&format!(
            "TITLE: {}\n",
            r["title"].as_str().unwrap_or("").replace('\n', " ")
        ));
        text.push_str(&format!("DATE: {}\n\n", r["published_at"].as_str().unwrap_or("")));
    }
    let date_str = chrono::Utc::now().format("%Y-%m-%d").to_string();
    let mut headers = HeaderMap::new();
    headers.insert(header::CONTENT_TYPE, HeaderValue::from_static("text/plain; charset=utf-8"));
    headers.insert(
        header::CONTENT_DISPOSITION,
        HeaderValue::from_str(&format!(
            "attachment; filename=\"selfrss-favorite-{}.txt\"",
            date_str
        ))
        .unwrap(),
    );
    (headers, text).into_response()
}

async fn api_favorites_import(State(st): State<Shared>, body: Bytes) -> Response {
    let v = parse_body(&body);
    let favorites = match body_str(&v, "favorites") {
        Some(f) if !f.is_empty() => f,
        _ => return err_json(StatusCode::BAD_REQUEST, "Favorites content required"),
    };
    let entries = parse_favorites(&favorites);
    if entries.is_empty() {
        return err_json(StatusCode::BAD_REQUEST, "No favorites found in file");
    }
    let mut imported = 0;
    let mut created = 0;
    let mut skipped = 0;
    let mut feed_by_url: HashMap<String, Option<i64>> = HashMap::new();
    for e in &entries {
        if e.url.is_empty() || e.feed.is_empty() {
            skipped += 1;
            continue;
        }
        let feed_id = if let Some(cached) = feed_by_url.get(&e.feed) {
            *cached
        } else {
            let id = query_one(&st, "SELECT id FROM feeds WHERE url = ?", params![e.feed])
                .and_then(|r| r["id"].as_i64());
            feed_by_url.insert(e.feed.clone(), id);
            id
        };
        let feed_id = match feed_id {
            Some(id) => id,
            None => {
                skipped += 1;
                continue;
            }
        };
        let article = query_one(
            &st,
            "SELECT id, is_starred FROM articles WHERE feed_id = ? AND url = ?",
            params![feed_id, e.url],
        );
        match article {
            None => {
                let title = if e.title.is_empty() { e.url.clone() } else { e.title.clone() };
                let published: Option<String> =
                    if e.published_at.is_empty() { None } else { Some(e.published_at.clone()) };
                let _ = exec(
                    &st,
                    "INSERT INTO articles (feed_id, title, url, published_at, is_starred) VALUES (?, ?, ?, ?, 1)",
                    params![feed_id, title, e.url, published],
                );
                created += 1;
            }
            Some(a) => {
                if a["is_starred"].as_i64().unwrap_or(0) != 0 {
                    skipped += 1;
                    continue;
                }
                let _ = exec(
                    &st,
                    "UPDATE articles SET is_starred = 1 WHERE id = ?",
                    params![a["id"].as_i64().unwrap_or(0)],
                );
                imported += 1;
            }
        }
    }
    Json(json!({
        "imported": imported, "created": created, "skipped": skipped, "total": entries.len()
    }))
    .into_response()
}

async fn api_not_found() -> Response {
    err_json(StatusCode::NOT_FOUND, "Not found")
}

async fn no_cache_api(req: Request, next: Next) -> Response {
    let is_api = req.uri().path().starts_with("/api/");
    let mut res = next.run(req).await;
    if is_api {
        let h = res.headers_mut();
        h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store, no-cache, must-revalidate"));
        h.insert(header::PRAGMA, HeaderValue::from_static("no-cache"));
        h.insert(header::EXPIRES, HeaderValue::from_static("0"));
    }
    res
}

#[tokio::main]
async fn main() {
    let root = app_root();
    let version = read_version(&root);
    let port: u16 = std::env::var("PORT")
        .ok()
        .and_then(|p| p.parse().ok())
        .unwrap_or(3347);
    let host = std::env::var("HOST").unwrap_or_else(|_| "0.0.0.0".to_string());
    let state: Shared = Arc::new(AppState {
        db: Mutex::new(open_db(&root)),
        root: root.clone(),
        version,
        service_name: std::env::var("SELFRSS_SERVICE").unwrap_or_else(|_| "selfrss".to_string()),
        git_branch: std::env::var("SELFRSS_BRANCH").unwrap_or_else(|_| "main".to_string()),
        refreshing: AtomicBool::new(false),
        http: reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::limited(10))
            .build()
            .expect("http client"),
    });

    // cron: 30分ごと (node-cron '*/30 * * * *' 相当、:00/:30 に実行)
    {
        let st = state.clone();
        tokio::spawn(async move {
            loop {
                let now = chrono::Local::now();
                let secs = now.timestamp().rem_euclid(1800);
                let wait = 1800 - secs;
                tokio::time::sleep(Duration::from_secs(wait as u64)).await;
                eprintln!("Cron: 全フィードを更新中");
                fetch_all_feeds(&st).await;
            }
        });
    }

    let api = Router::new()
        .route("/version", get(api_version))
        .route("/admin/restart", post(api_admin_restart))
        .route("/admin/update", post(api_admin_update))
        .route("/opml/import", post(api_opml_import))
        .route("/opml/export", get(api_opml_export))
        .route("/feeds/discover", post(api_feeds_discover))
        .route("/feeds", get(api_feeds_list).post(api_feeds_create))
        .route("/feeds/refresh-all", post(api_feeds_refresh_all))
        .route("/feeds/{id}", delete(api_feeds_delete).put(api_feeds_update))
        .route("/feeds/{id}/refresh", post(api_feed_refresh))
        .route("/feeds/{id}/mark-all-read", put(api_feed_mark_all_read))
        .route("/folders", get(api_folders_list).post(api_folders_create))
        .route("/folders/{id}", delete(api_folders_delete).put(api_folders_update))
        .route("/articles", get(api_articles_list))
        .route("/articles/{id}", get(api_article_get))
        .route("/articles/{id}/refetch", post(api_article_refetch))
        .route("/articles/{id}/read", put(api_article_read))
        .route("/articles/{id}/unread", put(api_article_unread))
        .route("/articles/{id}/star", put(api_article_star))
        .route("/articles/{id}/unstar", put(api_article_unstar))
        .route("/mark-all-read", put(api_mark_all_read))
        .route("/stats", get(api_stats))
        .route("/favorites/export", get(api_favorites_export))
        .route("/favorites/import", post(api_favorites_import))
        .fallback(api_not_found)
        .with_state(state.clone());

    let public_dir = root.join("public");
    let index_html = public_dir.join("index.html");
    let app = Router::new()
        .nest("/api", api)
        .fallback_service(
            ServeDir::new(&public_dir)
                .append_index_html_on_directories(true)
                .fallback(tower_http::services::ServeFile::new(index_html)),
        )
        .layer(middleware::from_fn(no_cache_api))
        .layer(CorsLayer::permissive())
        .layer(axum::extract::DefaultBodyLimit::max(10 * 1024 * 1024));

    let addr = format!("{}:{}", host, port);
    let listener = tokio::net::TcpListener::bind(&addr)
        .await
        .unwrap_or_else(|e| panic!("bind {} failed: {}", addr, e));
    println!("selfrss running at http://{}:{}", host, port);
    axum::serve(listener, app).await.expect("server error");
}
