//! **Cardigann**（Prowlarr / Jackett 的站点定义 YAML）解析与执行。
//!
//! ## 为什么值得做
//!
//! Prowlarr 维护着几百个索引器的**声明式定义**：一个 YAML 就说清了「搜索 URL 怎么拼、
//! 结果行怎么取、每列用哪个选择器」。本项目现在是**一站点一 `.rs` 文件**（28 家），
//! 接上这套定义等于**一个解析器覆盖上百个站**。
//!
//! 数据来源（详见 `docs/DATA-SOURCES.md` §2）：
//!
//! ```text
//! 清单：https://indexers.prowlarr.com/master/<VER>       ← JSON，577 条
//! 单站：https://indexers.prowlarr.com/master/<VER>/<id>  ← 该站的 YAML
//! ```
//!
//! ## ⚠️ 这是**子集**实现，不是完整 Cardigann
//!
//! 只做 `type == public` + `search` 段。**不做**：登录（`login`）、分类映射（`caps`）、
//! 分页模板、filter 全集、`download` 的 `before`/`after`、站点自定义 `headers`。
//!
//! 支持的 filter 见 [`FIELD_FILTERS`]（字段级）与 [`ROW_FILTERS`]（`rows.filters` 行级）。
//!
//! 2026-12-03 补了真实定义里最高频的一批 —— 在这之前只有 7 个字符串处理 filter，
//! 于是**目录站点的日期一直是原始文本**：
//!
//! - 日期：`dateparse` / `timeparse`（按 .NET 布局串解析）/ `reltime`（"3 hours ago"）
//! - 文本：`andmatch` / `tolower` / `toupper` / `trimprefix` / `trimsuffix`
//! - 编码：`urldecode` / `htmldecode` / `htmlencode`
//! - 行级：`andmatch`（整行含全部关键词才留）/ `sort`（按某字段排）/ `limit`（截断）
//!
//! 白名单外的 filter **原样跳过** —— 宁可留下脏文本，也不要因为一个不认识的 filter 丢掉整站
//! （只有**用户手写规则**会被白名单卡住；第三方目录定义放行并在状态栏报告）。
//!
//! ## `:has()` 的降级
//!
//! 真实定义里 `rows.selector` 会写成 `table tbody tr:has(a[href^="magnet:?"])`。
//! `bt_core::dom` 底层是 `scraper`，`:has` 支持情况不确定（本机不能编译，无法实测）。
//! 所以这里**自己把它拆掉**：`:has(X)` 从选择器里移除，改成「取到行之后，再用 X 在本行内
//! 查一次，非空才留下」。语义等价，且不依赖 `scraper` 的能力。
//!
//! ## 契约（与其它 provider 一致）
//!
//! **永不 panic、永不返回 `Err`**：失败落在 [`SearchOutcome::error`]。

use std::collections::{BTreeMap, HashSet};

use bt_core::dom::{attr, text_trim, Dom, ElementRef};
use bt_core::http::HttpClient;
use bt_core::normalize::{encode_uri_component, normalize, NumOrText, RawResult};
use bt_core::TorrentResult;
use chrono::{DateTime, FixedOffset, NaiveDate, NaiveDateTime, TimeZone, Utc};
use serde::{Deserialize, Serialize};
use serde_yaml::Value as Yaml;

use crate::SearchOutcome;

// ---------------------------------------------------------------------------
// 清单
// ---------------------------------------------------------------------------

/// 清单里的一条（只保留 `type == "public"`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CatalogEntry {
    /// 稳定 id（也是取 YAML 的文件名）。
    pub id: String,
    pub name: String,
    /// 语言标签，如 `zh-CN` / `en-US`。
    pub language: String,
    /// 站点主页（`links[]`）。搜索 URL 以它做 base。
    pub links: Vec<String>,
}

/// 解析 Prowlarr 的清单 JSON。
///
/// 只留 `type == "public"` —— `private` 要账号、`semi-private` 要 API key，
/// 两者都得先做凭据体系（`docs/DATA-SOURCES.md` §2.5 已记）。
pub fn parse_catalog(json: &str) -> Result<Vec<CatalogEntry>, String> {
    let root: serde_json::Value =
        serde_json::from_str(json).map_err(|e| format!("bad_json: {e}"))?;
    let arr = root
        .get("indexers")
        .and_then(serde_json::Value::as_array)
        // 清单也可能是裸数组（旧格式）—— 两种都认
        .or_else(|| root.as_array())
        .ok_or_else(|| "no_indexers".to_string())?;

    let mut out = Vec::new();
    let mut seen = HashSet::new();

    for it in arr {
        if it.get("type").and_then(serde_json::Value::as_str) != Some("public") {
            continue;
        }
        let id = it
            .get("id")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string();
        if id.is_empty() || !seen.insert(id.clone()) {
            continue;
        }
        let name = it
            .get("name")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(&id)
            .to_string();
        let language = it
            .get("language")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("")
            .to_string();
        let links: Vec<String> = it
            .get("links")
            .and_then(serde_json::Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(serde_json::Value::as_str)
                    .map(str::trim)
                    .filter(|u| u.starts_with("http://") || u.starts_with("https://"))
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();
        // 没有可用 base 的条目推不出搜索 URL，不留。
        if links.is_empty() {
            continue;
        }

        out.push(CatalogEntry {
            id,
            name,
            language,
            links,
        });
    }

    Ok(out)
}

/// 清单 URL。`ver` 从 `VERSIONS` 文件读，别硬编码（`docs/DATA-SOURCES.md` §2.1）。
pub fn catalog_url(ver: &str) -> String {
    format!("https://indexers.prowlarr.com/master/{ver}")
}

/// 单个定义的 URL。
pub fn definition_url(ver: &str, id: &str) -> String {
    format!("https://indexers.prowlarr.com/master/{ver}/{id}")
}

// ---------------------------------------------------------------------------
// 定义（YAML）
// ---------------------------------------------------------------------------

/// 一个站点的定义。字段几乎全部可选 —— 定义文件的版本差异很大，缺什么在执行时降级。
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct Definition {
    #[serde(rename = "type")]
    pub kind: Option<String>,
    #[serde(default)]
    pub links: Vec<String>,
    pub search: Option<RawSearch>,
    /// `login` 段存在 = 要账号，直接不支持。
    #[serde(default)]
    pub login: Option<Yaml>,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct RawSearch {
    #[serde(default)]
    pub paths: Vec<RawPath>,
    #[serde(default)]
    pub inputs: BTreeMap<String, Yaml>,
    pub rows: Option<RawRows>,
    #[serde(default)]
    pub fields: BTreeMap<String, RawField>,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct RawPath {
    #[serde(default)]
    pub path: String,
    #[serde(default)]
    pub method: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct RawRows {
    /// ⚠️ 从 YAML 里读出来是**含 `:has()`** 的原始串，执行前要过 [`strip_has`]。
    #[serde(default)]
    pub selector: String,
    /// 行级 filter（`andmatch` / `sort` / `limit`）。2026-12-03 补 ——
    /// 之前这个字段被整个忽略：定义里写了 `sort` 其实没生效，而且从结果上看不出来。
    #[serde(default)]
    pub filters: Vec<RawFilter>,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct RawField {
    pub selector: Option<String>,
    pub attribute: Option<String>,
    #[serde(default)]
    pub filters: Vec<RawFilter>,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct RawFilter {
    pub name: String,
    #[serde(default)]
    pub args: Option<Yaml>,
}

/// 解析一份定义 YAML。
pub fn parse_definition(yaml: &str) -> Result<Definition, String> {
    serde_yaml::from_str::<Definition>(yaml).map_err(|e| format!("bad_yaml: {e}"))
}

/// 这份定义能不能跑（不能跑就别拉它，省一次请求）。
pub fn is_supported(def: &Definition) -> bool {
    incompatible_reason(def).is_none()
}

/// 跑不了的话**为什么**。`None` = 能跑。
///
/// [`is_supported`] 只给布尔，够 `validate_rule` 用；但「目录成员批量拉取」必须能
/// 把原因说出来 —— 否则状态栏只能写「成功 6/6」，而用户搜出来一条结果都没有
///（这 6 个里有的要登录、有的是 POST）。原因码是稳定的机器标识，中文化在 UI 层做。
pub fn incompatible_reason(def: &Definition) -> Option<&'static str> {
    if def.login.is_some() {
        return Some("login");
    }
    let Some(search) = &def.search else {
        return Some("no_search");
    };
    let Some(path) = search.paths.first() else {
        return Some("no_path");
    };
    if path.path.trim().is_empty() {
        return Some("no_path");
    }
    if path.method.as_deref().unwrap_or("get").to_ascii_lowercase() != "get" {
        return Some("method_not_get");
    }
    if !search
        .rows
        .as_ref()
        .is_some_and(|r| !r.selector.trim().is_empty())
    {
        return Some("no_rows");
    }
    if search.fields.is_empty() {
        return Some("no_fields");
    }
    None
}

// ---------------------------------------------------------------------------
// 选择器
// ---------------------------------------------------------------------------

/// 把 `:has(...)` 从选择器里剥掉，返回 `(基础选择器, 行内必须命中的选择器列表)`。
///
/// 括号要**配对扫描**：`tr:has(a[href^="magnet:?"])` 里的 `)` 才是结尾，
/// 用 `find(')')` 会在 `:not(:has(x))` 这类嵌套上截错。
pub fn strip_has(selector: &str) -> (String, Vec<String>) {
    let chars: Vec<char> = selector.chars().collect();
    let mut base = String::with_capacity(selector.len());
    let mut inners = Vec::new();
    let mut i = 0;

    while i < chars.len() {
        let is_has = chars[i] == ':'
            && i + 4 < chars.len()
            && chars[i + 1] == 'h'
            && chars[i + 2] == 'a'
            && chars[i + 3] == 's'
            && chars[i + 4] == '(';

        if is_has {
            let start = i + 5;
            let mut depth = 1usize;
            let mut j = start;
            while j < chars.len() {
                match chars[j] {
                    '(' => depth += 1,
                    ')' => {
                        depth -= 1;
                        if depth == 0 {
                            break;
                        }
                    }
                    _ => {}
                }
                j += 1;
            }
            if depth == 0 {
                let inner: String = chars[start..j].iter().collect();
                if !inner.trim().is_empty() {
                    inners.push(inner.trim().to_string());
                }
                i = j + 1;
                continue;
            }
            // 括号没闭合：原样保留，别把选择器弄坏
        }

        base.push(chars[i]);
        i += 1;
    }

    (base.trim().to_string(), inners)
}

// ---------------------------------------------------------------------------
// URL 拼装
// ---------------------------------------------------------------------------

/// 拼搜索 URL。`inputs` 里的 `{{ .Keywords }}` / `{{ .Query.Keywords }}` 用编码后的关键词替换。
///
/// 含**其它**未解析占位符的 input 直接丢掉：那些是分类 id / 排序之类的站点专属参数，
/// 猜一个值反而可能让结果变空。
///
/// ⚠️ 参数按 **key 的字典序**拼（`inputs` 是 `BTreeMap`）—— 不是 YAML 里的声明顺序。
/// 服务端不看参数顺序，但**单测要按字典序写期望值**（2026-10-27 首轮 CI 就栽在这）。
pub fn search_url(def: &Definition, query: &str, page: u32) -> Option<String> {
    let base = def.links.first()?.trim_end_matches('/').to_string();
    let search = def.search.as_ref()?;
    let path = search.paths.first()?.path.trim();
    if path.is_empty() {
        return None;
    }

    let mut url = if path.starts_with("http://") || path.starts_with("https://") {
        path.to_string()
    } else {
        format!("{base}/{}", path.trim_start_matches('/'))
    };

    let kw = encode_uri_component(query.trim());
    let page_s = page.to_string();
    let mut sep = if url.contains('?') { '&' } else { '?' };

    for (k, v) in &search.inputs {
        // ⚠️ 替换后的值**已经编码过**，绝不能再 encode 一次 —— 否则
        // `%E6%B5%81` 会变成 `%25E6%25B5%2581`（首轮 CI 抓到的就是这个）。
        let Some(val) = fill_template(&yaml_text(v), &kw, &page_s) else {
            continue;
        };
        if val.trim().is_empty() {
            continue;
        }
        url.push(sep);
        sep = '&';
        url.push_str(&encode_uri_component(k));
        url.push('=');
        url.push_str(&val);
    }

    Some(url)
}

/// 关键词 / 页码两种占位符（Cardigann 里两种写法都见过）。
const KW_VARS: [&str; 2] = ["{{ .Keywords }}", "{{ .Query.Keywords }}"];
const PAGE_VARS: [&str; 2] = ["{{ .Page }}", "{{ .Query.Page }}"];

/// 把模板里的占位符换成**已编码**的值，其余片段就地编码。
///
/// 返回 `None` = 里面有**不认识的**占位符（分类 id / 排序模板变量）—— 调用方应丢掉这个 input。
///
/// 为什么要逐段处理而不是「先替换再整体编码」：整体编码会把已经编码好的
/// `%E6%B5%81` 再编一次（`%25E6...`）。这是 2026-10-27 首轮 CI 的真实失败。
fn fill_template(raw: &str, kw: &str, page: &str) -> Option<String> {
    let mut out = String::with_capacity(raw.len() + kw.len());
    let mut i = 0;

    while i < raw.len() {
        let lit_end = raw[i..].find("{{").map_or(raw.len(), |p| i + p);
        if lit_end > i {
            out.push_str(&encode_uri_component(&raw[i..lit_end]));
            i = lit_end;
            continue;
        }
        // 这里必然以 `{{` 开头
        let close = raw[i..].find("}}")?;
        let var = &raw[i..i + close + 2];
        let val = if KW_VARS.contains(&var) {
            kw
        } else if PAGE_VARS.contains(&var) {
            page
        } else {
            return None;
        };
        out.push_str(val);
        i += close + 2;
    }

    Some(out)
}

// ---------------------------------------------------------------------------
// 结果解析
// ---------------------------------------------------------------------------

/// 从一页 HTML 里取结果。**纯函数**，所以能离线单测。
pub fn parse_rows(def: &Definition, provider: &str, html: &str, base: &str) -> Vec<TorrentResult> {
    let Some(search) = &def.search else {
        return Vec::new();
    };
    let Some(rows_def) = &search.rows else {
        return Vec::new();
    };

    let (row_sel, has_filters) = strip_has(&rows_def.selector);
    if row_sel.is_empty() {
        return Vec::new();
    }

    let dom = Dom::parse(html);
    let rows = dom.select(&row_sel);

    // 行级 filter（`rows.filters`）。`andmatch` 边解析边剪；`sort` 要留排序键，收完再排；
    // `limit` 最后截断（顺序与定义里写的一致：sort 先于 limit）。
    let row_match = row_andmatch(&rows_def.filters);
    let sort_by = rows_def
        .filters
        .iter()
        .find(|f| f.name == "sort")
        .and_then(sort_args);
    let limit = rows_def
        .filters
        .iter()
        .find(|f| f.name == "limit")
        .and_then(limit_arg);

    let mut out: Vec<(TorrentResult, String)> = Vec::new();
    for row in rows {
        // `:has(...)` 的降级判定：行内必须能查到那些选择器
        if has_filters
            .iter()
            .any(|inner| dom.find(row, inner).is_empty())
        {
            continue;
        }

        // 行级 `andmatch`：整行文本必须包含全部关键词，否则整行丢掉
        if let Some(terms) = &row_match {
            let hay = text_trim(row).to_lowercase();
            if !terms.iter().all(|t| hay.contains(&t.to_lowercase())) {
                continue;
            }
        }

        let Some(title) =
            field_value(&dom, row, search.fields.get("title")).filter(|t| !t.trim().is_empty())
        else {
            continue;
        };

        let download = field_value(&dom, row, search.fields.get("download"));
        let (magnet, info_hash) = split_magnet(download.as_deref());

        // 排序键 = 定义里 `sort.by` 指向的那个字段的**原始值**（还没进 normalize）
        let sort_key = match &sort_by {
            Some((by, _)) => field_value(&dom, row, search.fields.get(by)).unwrap_or_default(),
            None => String::new(),
        };

        let result = normalize(&RawResult {
            provider: provider.to_string(),
            name: Some(title),
            magnet,
            info_hash,
            size: field_value(&dom, row, search.fields.get("size")).map(NumOrText::Text),
            seeders: field_value(&dom, row, search.fields.get("seeders")).map(NumOrText::Text),
            leechers: field_value(&dom, row, search.fields.get("leechers")).map(NumOrText::Text),
            date: field_value(&dom, row, search.fields.get("date")).map(NumOrText::Text),
            detail_url: field_value(&dom, row, search.fields.get("details"))
                .map(|u| absolute(base, &u)),
            category: field_value(&dom, row, search.fields.get("category")),
            ..Default::default()
        });
        out.push((result, sort_key));
    }

    if let Some((_, order)) = &sort_by {
        let desc = !order.eq_ignore_ascii_case("asc");
        out.sort_by(|a, b| cmp_keys(&a.1, &b.1, desc));
    }

    let mut rows: Vec<TorrentResult> = out.into_iter().map(|(r, _)| r).collect();
    if let Some(n) = limit {
        rows.truncate(n);
    }
    rows
}

/// 取一个字段的值：选择器 → 属性或文本 → filters。
fn field_value(dom: &Dom, row: ElementRef<'_>, field: Option<&RawField>) -> Option<String> {
    let field = field?;

    // 没有 selector ⇒ 用行元素本身（Cardigann 允许，`download` 常这么写）
    let el = match field.selector.as_deref().map(str::trim) {
        None | Some("") => row,
        Some(sel) => match dom.find(row, sel).into_iter().next() {
            Some(e) => e,
            None => return None,
        },
    };

    let raw = match field.attribute.as_deref().map(str::trim) {
        Some(a) if !a.is_empty() => attr(el, a)?,
        _ => text_trim(el),
    };

    let filtered = apply_filters(&raw, &field.filters);
    if filtered.trim().is_empty() {
        return None;
    }
    Some(filtered)
}

/// 磁力 → `(magnet, info_hash)`。`magnet:?xt=urn:btih:<hash>` 里的 hash 抠出来。
fn split_magnet(v: Option<&str>) -> (Option<String>, Option<String>) {
    let Some(v) = v.map(str::trim).filter(|s| s.starts_with("magnet:")) else {
        return (None, None);
    };
    let hash = v
        .split(|c| c == '?' || c == '&')
        .find_map(|part| part.strip_prefix("xt=urn:btih:"))
        .map(|h| h.split('&').next().unwrap_or(h).to_string());
    (Some(v.to_string()), hash)
}

/// 相对链接转绝对。
fn absolute(base: &str, href: &str) -> String {
    let base = base.trim_end_matches('/');
    if href.starts_with("http://") || href.starts_with("https://") {
        href.to_string()
    } else if href.starts_with('/') {
        format!("{base}{href}")
    } else {
        format!("{base}/{href}")
    }
}

/// filter 白名单。不认识的**原样跳过**（宁可脏一点，也别丢整站）。
pub fn apply_filters(input: &str, filters: &[RawFilter]) -> String {
    let mut cur = input.to_string();
    for f in filters {
        cur = match f.name.as_str() {
            "trim" => cur.trim().to_string(),
            "replace" => match pair(&f.args) {
                Some((from, to)) => cur.replace(&from, &to),
                None => cur,
            },
            "re_replace" => match pair(&f.args) {
                Some((from, to)) => match regex::Regex::new(&from) {
                    Ok(re) => re.replace_all(&cur, to.as_str()).to_string(),
                    Err(_) => cur,
                },
                None => cur,
            },
            "regexp" => match one(&f.args).and_then(|e| regex::Regex::new(&e).ok()) {
                Some(re) => re
                    .captures(&cur)
                    .and_then(|c| {
                        c.get(1)
                            .or_else(|| c.get(0))
                            .map(|m| m.as_str().to_string())
                    })
                    .unwrap_or_default(),
                None => cur,
            },
            "append" => match one(&f.args) {
                Some(s) => format!("{cur}{s}"),
                None => cur,
            },
            "prepend" => match one(&f.args) {
                Some(s) => format!("{s}{cur}"),
                None => cur,
            },
            "split" => match pair(&f.args) {
                Some((sep, idx)) => {
                    let want: usize = idx.trim().parse().unwrap_or(0);
                    cur.split(sep.as_str()).nth(want).unwrap_or("").to_string()
                }
                None => cur,
            },
            // —— 日期（2026-12-03）——
            // 输出统一成 `YYYY-MM-DD HH:MM:SS`（UTC）：这是 `bt_core::normalize` 认的形状，
            // 日期因此能一路走到 `TorrentResult::date`，UI 上不再是原始文本。
            "dateparse" | "timeparse" => match parse_with_layouts(&cur, &list(&f.args)) {
                Some(ts) => format_ts(ts),
                // 解析不出来 = 没有日期（UI 显示 `—`）。**不能**把原文留在 date 字段里 ——
                // 那正是这次要修的 bug（原文会让「按日期排序」看起来生效其实没有）。
                None => String::new(),
            },
            "reltime" => {
                match bt_core::normalize::parse_date(Some(&NumOrText::Text(cur.clone()))) {
                    Some(ts) => format_ts(ts),
                    None => String::new(),
                }
            }
            // —— 文本 ——
            "andmatch" => {
                let terms = list(&f.args);
                let hay = cur.to_lowercase();
                let hit =
                    !terms.is_empty() && terms.iter().all(|t| hay.contains(&t.to_lowercase()));
                if hit {
                    cur
                } else {
                    String::new()
                }
            }
            "tolower" => cur.to_lowercase(),
            "toupper" => cur.to_uppercase(),
            "trimprefix" => match one(&f.args) {
                Some(s) => match cur.strip_prefix(&s) {
                    Some(rest) => rest.to_string(),
                    None => cur,
                },
                None => cur,
            },
            "trimsuffix" => match one(&f.args) {
                Some(s) => match cur.strip_suffix(&s) {
                    Some(rest) => rest.to_string(),
                    None => cur,
                },
                None => cur,
            },
            // —— 编码 ——
            "urldecode" => urldecode(&cur),
            "htmldecode" => html_decode(&cur),
            "htmlencode" => html_encode(&cur),
            // 其余（`type` / `datefilter` / `multiply` …）原样放行
            _ => cur,
        };
    }
    cur
}

/// filters 的「两参数」形态：`["a","b"]` 或 `{from: a, to: b}`。
fn pair(args: &Option<Yaml>) -> Option<(String, String)> {
    match args.as_ref()? {
        Yaml::Sequence(seq) if seq.len() >= 2 => Some((yaml_text(&seq[0]), yaml_text(&seq[1]))),
        Yaml::Mapping(m) => Some((
            m.get(Yaml::String("from".into())).map(yaml_text)?,
            m.get(Yaml::String("to".into())).map(yaml_text)?,
        )),
        _ => None,
    }
}

/// filters 的「单参数」形态：`"x"` / `["x"]` / `{s: x}` / `{expr: x}`。
fn one(args: &Option<Yaml>) -> Option<String> {
    match args.as_ref()? {
        Yaml::String(_) | Yaml::Number(_) | Yaml::Bool(_) => Some(yaml_text(args.as_ref()?)),
        Yaml::Sequence(seq) => seq.first().map(yaml_text),
        Yaml::Mapping(m) => m
            .get(Yaml::String("s".into()))
            .or_else(|| m.get(Yaml::String("expr".into())))
            .map(yaml_text),
        _ => None,
    }
}

fn yaml_text(v: &Yaml) -> String {
    match v {
        Yaml::String(s) => s.clone(),
        Yaml::Number(n) => n.to_string(),
        Yaml::Bool(b) => b.to_string(),
        _ => String::new(),
    }
}

/// filters 的「多参数」形态：`["a","b"]` / `"a"` / `{s: x}`。`andmatch` / `dateparse` 用。
fn list(args: &Option<Yaml>) -> Vec<String> {
    match args.as_ref() {
        Some(Yaml::Sequence(seq)) => seq.iter().map(yaml_text).collect(),
        Some(Yaml::Mapping(m)) => m
            .get(Yaml::String("s".into()))
            .or_else(|| m.get(Yaml::String("expr".into())))
            .map(|v| vec![yaml_text(v)])
            .unwrap_or_default(),
        Some(v) => vec![yaml_text(v)],
        None => Vec::new(),
    }
}

// ---------------------------------------------------------------------------
// 行级 filter（`rows.filters`）
// ---------------------------------------------------------------------------

/// 行级 `andmatch` 的关键词表。`None` = 没这个 filter，或写了但没给词（那就不筛）。
fn row_andmatch(filters: &[RawFilter]) -> Option<Vec<String>> {
    let f = filters.iter().find(|f| f.name == "andmatch")?;
    let terms = list(&f.args);
    if terms.is_empty() {
        None
    } else {
        Some(terms)
    }
}

/// 行级 `sort` 的参数：`{by: date, order: desc}` 或 `["date", "desc"]`。默认 `desc`。
fn sort_args(f: &RawFilter) -> Option<(String, String)> {
    let default_order = || "desc".to_string();
    match f.args.as_ref()? {
        Yaml::Mapping(m) => {
            let by = m
                .get(Yaml::String("by".into()))
                .or_else(|| m.get(Yaml::String("field".into())))
                .map(yaml_text)?;
            let order = m
                .get(Yaml::String("order".into()))
                .map(yaml_text)
                .unwrap_or_else(default_order);
            Some((by, order))
        }
        Yaml::Sequence(seq) => Some((
            yaml_text(seq.first()?),
            seq.get(1).map(yaml_text).unwrap_or_else(default_order),
        )),
        _ => None,
    }
}

/// 行级 `limit` 的参数：`20` / `"20"` / `[20]`。`0` 当没写（别把站点截成空）。
fn limit_arg(f: &RawFilter) -> Option<usize> {
    let raw = list(&f.args).into_iter().next()?;
    let n: usize = raw.trim().parse().ok()?;
    if n == 0 {
        None
    } else {
        Some(n)
    }
}

/// 行级 `sort` 的比较：两边都能当数字就按数字，否则按字符串
/// （`YYYY-MM-DD…` 这种 ISO 形状正好可以字典序比较）。
fn cmp_keys(a: &str, b: &str, desc: bool) -> std::cmp::Ordering {
    let ord = match (a.parse::<f64>(), b.parse::<f64>()) {
        (Ok(x), Ok(y)) => x.partial_cmp(&y).unwrap_or(std::cmp::Ordering::Equal),
        _ => a.cmp(b),
    };
    if desc {
        ord.reverse()
    } else {
        ord
    }
}

// ---------------------------------------------------------------------------
// 日期：dateparse / timeparse / reltime
// ---------------------------------------------------------------------------

/// `dateparse` / `timeparse`：按定义里给的 .NET 布局串逐个试，成功返回毫秒时间戳。
///
/// Cardigann 的语义是「按给出的布局精确解析」（不做自然语言猜测），这里照做；
/// 全都对不上就返回 `None` —— 调用方把它当「没有日期」，而不是把原文留在 `date` 字段里。
fn parse_with_layouts(value: &str, layouts: &[String]) -> Option<i64> {
    let v = value.trim();
    if v.is_empty() {
        return None;
    }
    for layout in layouts {
        let Some(fmt) = dotnet_format(layout) else {
            continue;
        };
        // 带时区偏移的布局（`%z`）只有 `DateTime<FixedOffset>` 解析得出来
        if fmt.contains("%z") {
            if let Ok(dt) = DateTime::<FixedOffset>::parse_from_str(v, &fmt) {
                return Some(dt.timestamp_millis());
            }
        }
        if let Ok(dt) = NaiveDateTime::parse_from_str(v, &fmt) {
            return Some(Utc.from_utc_datetime(&dt).timestamp_millis());
        }
        if let Ok(d) = NaiveDate::parse_from_str(v, &fmt) {
            let dt = d.and_hms_opt(0, 0, 0)?;
            return Some(Utc.from_utc_datetime(&dt).timestamp_millis());
        }
    }
    None
}

/// 毫秒时间戳 → `YYYY-MM-DD HH:MM:SS`（UTC）。空串 = 没有日期。
///
/// ⚠️ 这个形状是**故意的**：`bt_core::normalize` 认它，所以日期能一路走到
/// `TorrentResult::date`，UI 上不再是原始文本。
fn format_ts(ts: i64) -> String {
    match Utc.timestamp_millis_opt(ts).single() {
        Some(dt) => dt.format("%Y-%m-%d %H:%M:%S").to_string(),
        None => String::new(),
    }
}

/// .NET（Cardigann 用）布局串 → chrono 格式串。
///
/// 只翻常见的 token；翻不动的字母**当字面量**保留（chrono 里非 `%` 开头就是字面量），
/// 于是那种布局解析时会失败、自动落到下一个布局 —— 比猜错语义安全。
fn dotnet_format(fmt: &str) -> Option<String> {
    let chars: Vec<char> = fmt.chars().collect();
    let mut out = String::with_capacity(fmt.len() + 8);
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        let mut n = 1;
        while i + n < chars.len() && chars[i + n] == c {
            n += 1;
        }
        let token: &str = match c {
            'y' => {
                if n >= 4 {
                    "%Y"
                } else {
                    "%y"
                }
            }
            'M' => match n {
                1 | 2 => "%m",
                3 => "%b",
                _ => "%B",
            },
            'd' => match n {
                1 | 2 => "%d",
                3 => "%a",
                _ => "%A",
            },
            'H' => "%H",
            'h' => "%I",
            'm' => "%M",
            's' => "%S",
            't' => "%p",
            // .NET `zzz` = `+08:00`；`z` / `zz` 是 1–2 位偏移，chrono 对不上，当字面量
            'z' => {
                if n == 3 {
                    "%:z"
                } else {
                    ""
                }
            }
            _ => "",
        };
        if token.is_empty() {
            for _ in 0..n {
                if c == '%' {
                    out.push_str("%%");
                } else {
                    out.push(c);
                }
            }
        } else {
            out.push_str(token);
        }
        i += n;
    }
    if out.is_empty() {
        None
    } else {
        Some(out)
    }
}

// ---------------------------------------------------------------------------
// 编码：urldecode / htmldecode / htmlencode
// ---------------------------------------------------------------------------

/// `%41%42` → `AB`。**不**把 `+` 当空格（Cardigann 的 urldecode 是 `Uri.UnescapeDataString`）。
fn urldecode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(h), Some(l)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                out.push(h * 16 + l);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(b: u8) -> Option<u8> {
    Some(match b {
        b'0'..=b'9' => b - b'0',
        b'a'..=b'f' => b - b'a' + 10,
        b'A'..=b'F' => b - b'A' + 10,
        _ => return None,
    })
}

/// 只解最常见的实体（命名 6 个 + 数字实体）。认不出的原样保留 —— 别吞内容。
fn html_decode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(pos) = rest.find('&') {
        out.push_str(&rest[..pos]);
        let tail = &rest[pos..];
        let Some(end) = tail.find(';').filter(|e| *e <= 10) else {
            out.push('&');
            rest = &tail[1..];
            continue;
        };
        let ent = &tail[1..end];
        match ent {
            "amp" => out.push('&'),
            "lt" => out.push('<'),
            "gt" => out.push('>'),
            "quot" => out.push('"'),
            "apos" | "#39" => out.push('\''),
            "nbsp" => out.push(' '),
            _ => match decode_numeric(ent) {
                Some(c) => out.push(c),
                None => out.push_str(&tail[..=end]),
            },
        }
        rest = &tail[end + 1..];
    }
    out.push_str(rest);
    out
}

fn decode_numeric(ent: &str) -> Option<char> {
    let num = ent.strip_prefix('#')?;
    let hex = num.strip_prefix('x').or_else(|| num.strip_prefix('X'));
    let code = match hex {
        Some(h) => u32::from_str_radix(h, 16).ok()?,
        None => num.parse::<u32>().ok()?,
    };
    char::from_u32(code)
}

fn html_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(c),
        }
    }
    out
}

/// 拉一次并解析。**永不 panic、永不返回 `Err`**。
pub async fn search_at(
    http: &HttpClient,
    def: &Definition,
    provider: &str,
    query: &str,
    page: u32,
) -> SearchOutcome {
    if !is_supported(def) {
        return SearchOutcome::err("unsupported_definition");
    }
    let Some(url) = search_url(def, query, page) else {
        return SearchOutcome::err("no_search_path");
    };

    let resp = http.get_text(&url, None).await;
    if let Some(e) = resp.error {
        return SearchOutcome::err(e);
    }
    let Some(html) = resp.html.filter(|h| !h.is_empty()) else {
        return SearchOutcome::err("no_html");
    };

    let base = def.links.first().map(String::as_str).unwrap_or("");
    SearchOutcome::ok(parse_rows(def, provider, &html, base))
}

#[cfg(test)]
mod tests {
    use super::*;

    const DMHY: &str = r#"
type: public
links: [https://share.dmhy.org/]
search:
  paths: [{ path: topics/list }]
  inputs: { keyword: "{{ .Keywords }}", sort_id: 0, order: date-desc }
  rows: { selector: 'table tbody tr:has(a[href^="magnet:?"])' }
  fields:
    title:    { selector: 'a[href^="/topics/view/"]' }
    download: { selector: 'a[href^="magnet:?"]', attribute: href }
    size:     { selector: 'td:nth-child(5)' }
    seeders:  { selector: 'td:nth-child(6)' }
    details:  { selector: 'a[href^="/topics/view/"]', attribute: href }
"#;

    #[test]
    fn catalog_keeps_only_public_with_links() {
        let json = r#"{"indexers":[
            {"id":"dmhy","name":"dmhy","type":"public","language":"zh-TW","links":["https://share.dmhy.org/"]},
            {"id":"priv","name":"私有","type":"private","links":["https://p.example/"]},
            {"id":"nolink","name":"没链接","type":"public","links":[]},
            {"id":"dmhy","name":"重复","type":"public","links":["https://share.dmhy.org/"]},
            {"id":"bad","name":"坏协议","type":"public","links":["ftp://x/"]}
        ]}"#;
        let list = parse_catalog(json).unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].id, "dmhy");
        assert_eq!(list[0].language, "zh-TW");
        assert_eq!(list[0].links, vec!["https://share.dmhy.org/"]);

        // 裸数组也认
        assert_eq!(
            parse_catalog(r#"[{"id":"a","type":"public","links":["https://a/"]}]"#)
                .unwrap()
                .len(),
            1
        );
        assert_eq!(parse_catalog("{}").unwrap_err(), "no_indexers");
        assert!(parse_catalog("<html>").unwrap_err().starts_with("bad_json"));
    }

    #[test]
    fn definition_parses_the_real_dmhy_shape() {
        let def = parse_definition(DMHY).unwrap();
        assert_eq!(def.kind.as_deref(), Some("public"));
        assert_eq!(def.links, vec!["https://share.dmhy.org/"]);
        let search = def.search.as_ref().unwrap();
        assert_eq!(search.paths.len(), 1);
        assert_eq!(search.paths[0].path, "topics/list");
        assert!(search.rows.as_ref().unwrap().selector.contains(":has("));
        assert_eq!(search.fields.len(), 5);
        assert!(is_supported(&def));
    }

    #[test]
    fn unsupported_definitions_are_rejected() {
        // POST 不支持
        let post = parse_definition(
            "links: [https://x/]\nsearch:\n  paths: [{path: q, method: post}]\n  rows: {selector: tr}\n  fields: {title: {selector: a}}\n",
        )
        .unwrap();
        assert!(!is_supported(&post));

        // 要登录
        let login = parse_definition(
            "login: {path: login.php}\nlinks: [https://x/]\nsearch:\n  paths: [{path: q}]\n  rows: {selector: tr}\n  fields: {title: {selector: a}}\n",
        )
        .unwrap();
        assert!(!is_supported(&login));

        // 没有 search
        let empty = parse_definition("links: [https://x/]\n").unwrap();
        assert!(!is_supported(&empty));
    }

    /// 目录批量拉取要靠原因码告诉用户「这 6 个为什么一条结果都没有」。
    /// 每个分支都断言**具体码**，不然退化成一个布尔就又回到「成功 6/6」。
    #[test]
    fn incompatible_reason_names_the_first_blocker() {
        let post = parse_definition(
            "links: [https://x/]\nsearch:\n  paths: [{path: q, method: post}]\n  rows: {selector: tr}\n  fields: {title: {selector: a}}\n",
        )
        .unwrap();
        assert_eq!(incompatible_reason(&post), Some("method_not_get"));

        let login = parse_definition(
            "login: {path: login.php}\nlinks: [https://x/]\nsearch:\n  paths: [{path: q}]\n  rows: {selector: tr}\n  fields: {title: {selector: a}}\n",
        )
        .unwrap();
        assert_eq!(incompatible_reason(&login), Some("login"));

        let no_search = parse_definition("links: [https://x/]\n").unwrap();
        assert_eq!(incompatible_reason(&no_search), Some("no_search"));

        let no_path =
            parse_definition("search:\n  rows: {selector: tr}\n  fields: {a: {}}\n").unwrap();
        assert_eq!(incompatible_reason(&no_path), Some("no_path"));

        // 有 paths 但没有 rows ⇒ 连行都选不出来
        let no_rows =
            parse_definition("search:\n  paths: [{path: q}]\n  fields: {a: {}}\n").unwrap();
        assert_eq!(incompatible_reason(&no_rows), Some("no_rows"));

        // 有 rows 但没有 fields ⇒ 选出行也没东西可填
        let no_fields =
            parse_definition("search:\n  paths: [{path: q}]\n  rows: {selector: tr}\n").unwrap();
        assert_eq!(incompatible_reason(&no_fields), Some("no_fields"));

        // 全齐 ⇒ 能跑
        let ok = parse_definition(
            "search:\n  paths: [{path: q}]\n  rows: {selector: tr}\n  fields: {title: {selector: a}}\n",
        )
        .unwrap();
        assert_eq!(incompatible_reason(&ok), None);
    }

    #[test]
    fn strip_has_removes_all_levels() {
        assert_eq!(
            strip_has(r#"table tbody tr:has(a[href^="magnet:?"])"#),
            (
                "table tbody tr".to_string(),
                vec![r#"a[href^="magnet:?"]"#.to_string()]
            )
        );
        // 嵌套括号不能提前截断
        let (base, inners) = strip_has("tr:has(td:not(:has(a)))");
        assert_eq!(base, "tr");
        assert_eq!(inners, vec!["td:not(:has(a))".to_string()]);
        // 没有 :has 就原样返回
        assert_eq!(strip_has("ul li"), ("ul li".to_string(), Vec::new()));
        // 括号没闭合时不能把选择器吃坏
        assert_eq!(strip_has("tr:has(a"), ("tr:has(a".to_string(), Vec::new()));
    }

    #[test]
    fn search_url_substitutes_keywords_and_drops_other_placeholders() {
        let def = parse_definition(DMHY).unwrap();
        let url = search_url(&def, "流浪地球", 1).unwrap();
        // ⚠️ 参数按 key 的**字典序**：keyword < order < sort_id（不是 YAML 声明顺序）
        assert_eq!(
            url,
            "https://share.dmhy.org/topics/list?keyword=%E6%B5%81%E6%B5%AA%E5%9C%B0%E7%90%83&order=date-desc&sort_id=0"
        );
        // 回归：关键词**只能编码一次**（首轮 CI 出现过 %25E6%25B5%2581 的双重编码）
        assert!(!url.contains("%25E6"), "{url}");
    }

    #[test]
    fn search_url_keeps_page_and_absolute_paths() {
        let def = parse_definition(
            "links: [https://x/]\nsearch:\n  paths: [{path: 'https://x/api?q=1'}]\n  inputs: {k: '{{ .Keywords }}', p: '{{ .Page }}'}\n  rows: {selector: tr}\n  fields: {title: {selector: a}}\n",
        )
        .unwrap();
        assert_eq!(
            search_url(&def, "a", 3).unwrap(),
            "https://x/api?q=1&k=a&p=3"
        );
    }

    #[test]
    fn unknown_placeholders_drop_the_input_entirely() {
        let def = parse_definition(
            "links: [https://x/]\nsearch:\n  paths: [{path: q}]\n  inputs: {kw: '{{ .Keywords }}', cat: '{{ .Categories }}'}\n  rows: {selector: tr}\n  fields: {title: {selector: a}}\n",
        )
        .unwrap();
        let url = search_url(&def, "abc", 1).unwrap();
        // 认识的占位符保留，不认识的（分类 id）整条丢掉
        assert!(url.contains("kw=abc"), "{url}");
        assert!(!url.contains("cat="), "{url}");
    }

    #[test]
    fn filters_apply_the_whitelist() {
        let f = |yaml: &str| -> RawFilter { serde_yaml::from_str(yaml).unwrap() };

        assert_eq!(
            apply_filters("a-b-c", &[f("{name: replace, args: ['-', ' ']}")]),
            "a b c"
        );
        assert_eq!(apply_filters("  x  ", &[f("{name: trim}")]), "x");
        assert_eq!(
            apply_filters("720p", &[f("{name: append, args: ' HD'}")]),
            "720p HD"
        );
        // YAML 单引号不处理转义 ⇒ 这里要传 `S(\d+)E`，Rust 里写成 `\\d`
        assert_eq!(
            apply_filters("S01E02", &[f("{name: regexp, args: 'S(\\d+)E'}")]),
            "01"
        );
        assert_eq!(
            apply_filters("a1b2", &[f("{name: re_replace, args: ['[0-9]', '#']}")]),
            "a#b#"
        );
        assert_eq!(
            apply_filters("x|y|z", &[f("{name: split, args: ['|', '1']}")]),
            "y"
        );
        // 不认识的 filter 原样放行（不能丢站）—— 这里用 `type`，它确实还没实现
        assert_eq!(
            apply_filters("keep", &[f("{name: type, args: 'magnet'}")]),
            "keep"
        );
    }

    #[test]
    fn parse_rows_extracts_fields_and_respects_has_filter() {
        let def = parse_definition(DMHY).unwrap();
        let html = r#"
            <table><tbody>
              <tr>
                <td><a href="/topics/view/1">片名 A</a></td>
                <td><a href="magnet:?xt=urn:btih:aaaa&amp;dn=x">磁力</a></td>
                <td>x</td><td>y</td>
                <td>1.5 GB</td><td>42</td>
              </tr>
              <tr><td><a href="/topics/view/2">没有磁力的行</a></td></tr>
            </tbody></table>
        "#;

        let rows = parse_rows(&def, "cardigann:dmhy", html, "https://share.dmhy.org");
        // 第二行没有磁力锚点 ⇒ 被 `:has(...)` 的降级判定筛掉
        assert_eq!(rows.len(), 1);
        let r = &rows[0];
        assert_eq!(r.name, "片名 A");
        assert_eq!(r.provider, "cardigann:dmhy");
        assert_eq!(r.magnet.as_deref(), Some("magnet:?xt=urn:btih:aaaa&dn=x"));
        assert_eq!(r.info_hash.as_deref(), Some("aaaa"));
        assert_eq!(r.seeders, Some(42));
        assert_eq!(
            r.detail_url.as_deref(),
            Some("https://share.dmhy.org/topics/view/1")
        );
    }
}

/// 把一条用户规则包装成 `Provider`，这样它就能进聚合层。
///
/// ⚠️ **`id()` / `name()` 要求 `&'static str`** —— 与 Torznab 同一个办法：构造时
/// `Box::leak` 一次，之后一直用。代价是每次搜索每规则漏 2 个小 String
/// （`AGENTS.md` 里对 Torznab 那条注释说的就是这件事；换成 `Cow` 要改 trait 签名，
/// 不值得为一次搜索漏几十字节去动公共 API）。
pub struct RuleProvider {
    id: &'static str,
    name: &'static str,
    def: Definition,
}

impl RuleProvider {
    pub fn new(id: &str, name: &str, def: Definition) -> Self {
        Self {
            id: Box::leak(id.to_string().into_boxed_str()),
            name: Box::leak(name.to_string().into_boxed_str()),
            def,
        }
    }
}

impl crate::Provider for RuleProvider {
    fn id(&self) -> &'static str {
        self.id
    }

    fn name(&self) -> &'static str {
        self.name
    }

    fn search<'a>(
        &'a self,
        http: &'a HttpClient,
        query: &'a str,
        page: u32,
    ) -> crate::BoxFuture<'a, SearchOutcome> {
        Box::pin(search_at(http, &self.def, self.id, query, page))
    }
}

// ---------------------------------------------------------------------------
// 用户规则（`sources.json` 的 `rule` 字段）
// ---------------------------------------------------------------------------

/// 字段级 filter 白名单（`search.fields.*.filters`）—— **我们真的实现了**的那些。
///
/// 白名单外的一律拒绝导入 —— 不是"悄悄忽略"。否则用户写了没实现的 filter 却发现字段是空的，
/// 会以为是站点问题（`docs/SOURCES-DESIGN.md` D3：失败归因要清楚）。
pub const FIELD_FILTERS: &[&str] = &[
    "replace",
    "re_replace",
    "append",
    "prepend",
    "trim",
    "split",
    "regexp",
    // 2026-12-03：日期 / 文本 / 编码
    "dateparse",
    "timeparse",
    "reltime",
    "andmatch",
    "tolower",
    "toupper",
    "trimprefix",
    "trimsuffix",
    "urldecode",
    "htmldecode",
    "htmlencode",
];

/// 行级 filter 白名单（`search.rows.filters`）。`andmatch` 两边都有（上游语义如此）。
pub const ROW_FILTERS: &[&str] = &["andmatch", "sort", "limit"];

/// 给用户看的一行白名单（`import_error_text` 用）。
///
/// ⚠️ 它只是 [`FIELD_FILTERS`] ∪ [`ROW_FILTERS`] 的并集，**不参与校验** ——
/// 某个 filter 能不能用在某个位置，看上面两张表（有单测钉着不漂移）。
pub const SUPPORTED_FILTERS: &[&str] = &[
    "replace",
    "re_replace",
    "append",
    "prepend",
    "trim",
    "split",
    "regexp",
    "dateparse",
    "timeparse",
    "reltime",
    "andmatch",
    "tolower",
    "toupper",
    "trimprefix",
    "trimsuffix",
    "urldecode",
    "htmldecode",
    "htmlencode",
    "sort",
    "limit",
];

/// 规则里第一个**不支持**的 filter 名（`None` = 全在白名单内）。
///
/// 字段级与行级分开查 —— `sort` 挂在字段上也算错（它只有行级语义）。
pub fn unsupported_filter(def: &Definition) -> Option<String> {
    let search = def.search.as_ref()?;
    for field in search.fields.values() {
        for f in &field.filters {
            if !FIELD_FILTERS.contains(&f.name.as_str()) {
                return Some(f.name.clone());
            }
        }
    }
    if let Some(rows) = &search.rows {
        for f in &rows.filters {
            if !ROW_FILTERS.contains(&f.name.as_str()) {
                return Some(f.name.clone());
            }
        }
    }
    None
}

/// 用户规则 JSON → [`Definition`]。
///
/// 接受两种形态：
///
/// 1. **扁平形态**（`docs/SOURCES-DESIGN.md` §2 给用户写的那种，字段少、好写）：
///    `{ "base", "search": { "path", "method"? , "inputs"? }, "rows", "fields" }`
/// 2. **Cardigann 形态**（有 `search.paths[]`）—— 我们自己序列化出来的就是这种，
///    也方便用户直接贴 Prowlarr 的定义转成 JSON
///
/// 校验两件事：能不能跑（[`is_supported`]）、filter 是否全在白名单里。
pub fn from_user_rule(v: &serde_json::Value) -> Result<Definition, String> {
    // 形态 2：已经是 Cardigann 形状
    if v.get("search")
        .and_then(|s| s.get("paths"))
        .and_then(serde_json::Value::as_array)
        .is_some()
    {
        let def: Definition =
            serde_json::from_value(v.clone()).map_err(|e| format!("bad_rule: {e}"))?;
        return strict_validate(def);
    }

    // 形态 1：扁平
    let base = v
        .get("base")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("")
        .trim();
    if !(base.starts_with("http://") || base.starts_with("https://")) {
        return Err("rule_base_invalid".to_string());
    }

    let search = v
        .get("search")
        .ok_or_else(|| "rule_no_search".to_string())?;
    let path = search
        .get("path")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("")
        .trim();
    if path.is_empty() {
        return Err("rule_no_path".to_string());
    }
    let method = search
        .get("method")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("GET");
    let inputs = search
        .get("inputs")
        .cloned()
        .unwrap_or_else(|| serde_json::json!({}));

    let rows = v
        .get("rows")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|r| !r.is_empty())
        .ok_or_else(|| "rule_no_rows".to_string())?;
    let fields = v
        .get("fields")
        .cloned()
        .ok_or_else(|| "rule_no_fields".to_string())?;

    // 拼成 Cardigann 形状再反序列化 —— 只维护**一套**解析路径
    let shape = serde_json::json!({
        "type": "public",
        "links": [base],
        "search": {
            "paths": [{ "path": path, "method": method }],
            "inputs": inputs,
            "rows": { "selector": rows },
            "fields": fields,
        }
    });

    let def: Definition = serde_json::from_value(shape).map_err(|e| format!("bad_rule: {e}"))?;
    strict_validate(def)
}

/// 能不能跑 + filter 白名单，两关一起过（YAML 路径也走这里）。
pub fn validate_rule(def: Definition) -> Result<Definition, String> {
    if !is_supported(&def) {
        return Err("rule_unsupported".to_string());
    }
    Ok(def)
}

/// All filter names outside the whitelist (deduped, in first-seen order).
///
/// Used for a degraded-mode notice: do not block, but tell the caller so the UI can
/// say "N members use unimplemented filters, their date may be raw text".
pub fn unsupported_filters(def: &Definition) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let Some(search) = def.search.as_ref() else {
        return out;
    };
    for field in search.fields.values() {
        for f in &field.filters {
            if !FIELD_FILTERS.contains(&f.name.as_str()) && !out.contains(&f.name) {
                out.push(f.name.clone());
            }
        }
    }
    if let Some(rows) = &search.rows {
        for f in &rows.filters {
            if !ROW_FILTERS.contains(&f.name.as_str()) && !out.contains(&f.name) {
                out.push(f.name.clone());
            }
        }
    }
    out
}

/// Hand-written rules only: structure AND filter whitelist.
///
/// The user wrote it, so naming the offending filter is actionable. Third-party
/// definitions (Prowlarr) go through [`validate_rule`] instead -- they cannot be fixed
/// by the user, and rejecting them would just make the feature look broken.
fn strict_validate(def: Definition) -> Result<Definition, String> {
    let def = validate_rule(def)?;
    if let Some(bad) = unsupported_filter(&def) {
        return Err(format!("unsupported_filter:{bad}"));
    }
    Ok(def)
}

#[cfg(test)]
mod rule_tests {
    use super::*;

    fn flat_rule() -> serde_json::Value {
        serde_json::json!({
            "base": "https://share.dmhy.org",
            "search": {
                "path": "/topics/list",
                "inputs": { "keyword": "{{ .Keywords }}" }
            },
            "rows": "table tbody tr:has(a[href^=\"magnet:?\"])",
            "fields": {
                "title": { "selector": "a" },
                "download": { "selector": "a[href^=\"magnet:?\"]", "attribute": "href" }
            }
        })
    }

    #[test]
    fn flat_rule_becomes_a_runnable_definition() {
        let def = from_user_rule(&flat_rule()).unwrap();
        assert!(is_supported(&def));
        assert!(unsupported_filter(&def).is_none());
        assert_eq!(
            search_url(&def, "abc", 1).unwrap(),
            "https://share.dmhy.org/topics/list?keyword=abc"
        );
    }

    #[test]
    fn cardigann_shaped_rule_also_works_and_round_trips() {
        let flat = from_user_rule(&flat_rule()).unwrap();
        let canonical = serde_json::to_value(&flat).unwrap();
        // 序列化出来的是 Cardigann 形状（search.paths[]），要能再读回去
        assert!(canonical
            .get("search")
            .and_then(|s| s.get("paths"))
            .is_some());
        let back = from_user_rule(&canonical).unwrap();
        assert_eq!(back.links, flat.links);
        assert_eq!(
            search_url(&back, "abc", 1).unwrap(),
            search_url(&flat, "abc", 1).unwrap()
        );
    }

    #[test]
    fn missing_bits_are_named_exactly() {
        let mut v = flat_rule();
        v["base"] = serde_json::json!("ftp://nope/");
        assert_eq!(from_user_rule(&v).unwrap_err(), "rule_base_invalid");

        let mut v = flat_rule();
        v.as_object_mut().unwrap().remove("rows");
        assert_eq!(from_user_rule(&v).unwrap_err(), "rule_no_rows");

        let mut v = flat_rule();
        v.as_object_mut().unwrap().remove("fields");
        assert_eq!(from_user_rule(&v).unwrap_err(), "rule_no_fields");

        let mut v = flat_rule();
        v.as_object_mut().unwrap().remove("search");
        assert_eq!(from_user_rule(&v).unwrap_err(), "rule_no_search");
    }

    #[test]
    fn unsupported_filters_are_rejected_with_the_name() {
        let mut v = flat_rule();
        v["fields"]["title"]["filters"] = serde_json::json!([{ "name": "type" }]);
        // 名字要带在错误里 —— 用户才知道该删哪个
        assert_eq!(from_user_rule(&v).unwrap_err(), "unsupported_filter:type");

        // 白名单内的照旧通过
        let mut v = flat_rule();
        v["fields"]["title"]["filters"] = serde_json::json!([{ "name": "trim" }]);
        assert!(from_user_rule(&v).is_ok());

        // 2026-12-03 起 dateparse 是**实现过**的 ⇒ 手写规则不再被它挡住
        let mut v = flat_rule();
        v["fields"]["title"]["filters"] =
            serde_json::json!([{ "name": "dateparse", "args": "yyyy-MM-dd" }]);
        assert!(from_user_rule(&v).is_ok());
    }

    #[test]
    fn third_party_definitions_tolerate_unknown_filters_but_report_them() {
        // 真实情况：很多定义用了我们没实现的 filter（`type` 是最常见的一个）。
        // 拒绝它们 = 用户看到「成功 6/6」却一条结果都没有。
        let yaml = r#"
type: public
links:
  - https://share.dmhy.org/
search:
  paths:
    - path: topics/list
  rows:
    selector: "table tbody tr"
  fields:
    title:
      selector: a
    date:
      selector: td
      filters:
        - name: dateparse
          args: "yyyy-MM-dd"
        - name: type
          args: magnet
"#;
        let def = parse_definition(yaml).unwrap();
        // 目录路径：只校验结构，filter 放行
        assert!(validate_rule(def.clone()).is_ok());
        // `dateparse` 已经实现 ⇒ 只报 `type`
        assert_eq!(unsupported_filters(&def), vec!["type"]);
        // 手写路径：仍报名字（用户能改）
        assert!(from_user_rule(&serde_json::to_value(&def).unwrap()).is_err());
    }

    #[test]
    fn dateparse_turns_raw_text_into_a_real_date() {
        let f = |yaml: &str| -> RawFilter { serde_yaml::from_str(yaml).unwrap() };

        assert_eq!(
            apply_filters("2024-03-05", &[f("{name: dateparse, args: 'yyyy-MM-dd'}")]),
            "2024-03-05 00:00:00"
        );
        // 多个布局逐个试：第一个对不上就用第二个
        assert_eq!(
            apply_filters(
                "05.03.2024 13:45",
                &[f(
                    "{name: dateparse, args: ['yyyy-MM-dd', 'dd.MM.yyyy HH:mm']}"
                )]
            ),
            "2024-03-05 13:45:00"
        );
        // 月名 + 不补零的日（chrono 解析对补零是宽松的）
        assert_eq!(
            apply_filters("Mar 5 2024", &[f("{name: dateparse, args: 'MMM d yyyy'}")]),
            "2024-03-05 00:00:00"
        );
        // 解析不出来 ⇒ 空串（字段落成 `—`），**不能**把原文当日期用
        assert_eq!(
            apply_filters("昨天", &[f("{name: dateparse, args: 'yyyy-MM-dd'}")]),
            ""
        );
        // 真正的判据：输出必须能被 bt-core 认成日期（否则「日期不再是原始文本」只是口号）
        let normalized = apply_filters("2024-03-05", &[f("{name: dateparse, args: 'yyyy-MM-dd'}")]);
        assert_eq!(
            bt_core::normalize::format_date(bt_core::normalize::parse_date(Some(
                &NumOrText::Text(normalized)
            ))),
            "2024-03-05"
        );
    }

    #[test]
    fn reltime_and_the_text_filters_do_what_they_say() {
        let f = |yaml: &str| -> RawFilter { serde_yaml::from_str(yaml).unwrap() };

        // reltime 复用 bt-core 那套「3 hours ago / yesterday / 昨天」的解析
        assert!(!apply_filters("2 hours ago", &[f("{name: reltime}")]).is_empty());
        assert_eq!(
            apply_filters(
                "1080p BluRay x264",
                &[f("{name: andmatch, args: ['1080p', 'bluray']}")]
            ),
            "1080p BluRay x264"
        );
        assert_eq!(
            apply_filters(
                "1080p WEB-DL",
                &[f("{name: andmatch, args: ['1080p', 'BluRay']}")]
            ),
            ""
        );
        assert_eq!(apply_filters("AbC", &[f("{name: tolower}")]), "abc");
        assert_eq!(apply_filters("AbC", &[f("{name: toupper}")]), "ABC");
        assert_eq!(
            apply_filters("[4K] 片名", &[f("{name: trimprefix, args: '[4K] '}")]),
            "片名"
        );
        assert_eq!(
            apply_filters("片名 [4K]", &[f("{name: trimsuffix, args: ' [4K]'}")]),
            "片名"
        );
        assert_eq!(
            apply_filters("a%20b%2Fc", &[f("{name: urldecode}")]),
            "a b/c"
        );
        assert_eq!(
            apply_filters("a &amp; b &#39;q&#39;", &[f("{name: htmldecode}")]),
            "a & b 'q'"
        );
        assert_eq!(
            apply_filters("a & b <c>", &[f("{name: htmlencode}")]),
            "a &amp; b &lt;c&gt;"
        );
    }

    #[test]
    fn row_level_sort_and_limit_are_applied() {
        let yaml = r#"
type: public
links: [https://example.com/]
search:
  paths:
    - path: search
  rows:
    selector: "table tbody tr"
    filters:
      - name: sort
        args:
          by: date
          order: desc
      - name: limit
        args: 2
  fields:
    title:
      selector: a
    date:
      selector: "td.d"
"#;
        let def = parse_definition(yaml).unwrap();
        assert!(is_supported(&def));
        assert!(
            unsupported_filter(&def).is_none(),
            "行级 sort / limit 必须在白名单里"
        );

        let html = r#"
            <table><tbody>
              <tr><td class="d">2024-01-01</td><td><a>old</a></td></tr>
              <tr><td class="d">2024-03-01</td><td><a>new</a></td></tr>
              <tr><td class="d">2024-02-01</td><td><a>mid</a></td></tr>
            </tbody></table>
        "#;
        let rows = parse_rows(&def, "cardigann:t", html, "https://example.com");
        // 三行 → 按 date 降序 → 只留前两条
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].name, "new");
        assert_eq!(rows[1].name, "mid");
        // 日期真的进了 TorrentResult（不是原始文本）
        assert_eq!(rows[0].date_text, "2024-03-01");
    }

    #[test]
    fn row_level_andmatch_drops_rows_without_the_keywords() {
        let yaml = r#"
type: public
links: [https://example.com/]
search:
  paths:
    - path: search
  rows:
    selector: "table tbody tr"
    filters:
      - name: andmatch
        args: ["1080p"]
  fields:
    title:
      selector: a
"#;
        let def = parse_definition(yaml).unwrap();
        let html = r#"
            <table><tbody>
              <tr><td><a>片名 1080p</a></td></tr>
              <tr><td><a>片名 720p</a></td></tr>
            </tbody></table>
        "#;
        let rows = parse_rows(&def, "cardigann:t", html, "https://example.com");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].name, "片名 1080p");
    }

    #[test]
    fn the_two_whitelists_stay_in_step_with_the_public_one() {
        for f in FIELD_FILTERS.iter().chain(ROW_FILTERS.iter()) {
            assert!(
                SUPPORTED_FILTERS.contains(f),
                "{f} 在字段/行白名单里，却没进 SUPPORTED_FILTERS（报错文案会漏掉它）"
            );
        }
    }

    #[test]
    fn post_rules_are_unsupported_for_now() {
        let mut v = flat_rule();
        v["search"]["method"] = serde_json::json!("POST");
        assert_eq!(from_user_rule(&v).unwrap_err(), "rule_unsupported");
    }
}
