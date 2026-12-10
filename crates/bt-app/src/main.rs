//! # bt-app —— 唯一的 UI（M4）
//!
//! ## ⚠️ 线程模型：这一层最容易写错的地方（`docs/ROADMAP.md` §2.2）
//!
//! 两边的约束是硬的，而且互相冲突：
//!
//! - **网络 IO 必须在 tokio 运行时上跑**（`bt_providers` / `bt_downloaders` 都是
//!   `async`，内部是 reqwest）。
//! - **Slint 的 UI 是单线程的**：组件、属性、模型都不是 `Send`，**只能**在跑事件循环
//!   的那个线程上碰。
//!
//! 所以规矩是：
//!
//! 1. 后台任务**绝不能直接改 UI 属性**。要改就把「数据 + 一个 `Weak<AppWindow>`」
//!    装进 `slint::invoke_from_event_loop(...)`，由事件循环线程去改。
//! 2. 因此后台闭包里**不能捕获 `Rc`**（`invoke_from_event_loop` 要求
//!    `FnOnce() + Send + 'static`）。UI 侧的可变状态因此放在
//!    [`STATE`] 这个 **thread-local** 里 —— 它只在 UI 线程被访问，
//!    后台闭包只捕获安全的、拥有所有权的数据。
//! 3. **每站一回来就更新**，不要「等全部跑完再一次性填」。这正是
//!    `bt_providers::aggregate::search_stream` 存在的理由：
//!    17 家并发、慢站不拖累快站，用户先看到先回来的那些。
//!    ⚠️ 而且列表模型要**增量 push**（[`UiState::rows_model`]），
//!    否则每来一站就重建模型会把用户的滚动位置顶回去。
//!
//! ## 状态放在哪
//!
//! - [`AppState`]（`ui_model`）：**权威**的行/状态条数据，纯逻辑、有单测。
//! - `ui.rows` / `ui.providers`：它的**镜像**，喂给 Slint 渲染。
//! - 行号 = `AppState.rows` 的下标；`.slint` 的按钮把行号回传（`push-row(int)`）。

// ⚠️ **Windows 子系统** —— 不加这一行，exe 启动时会**带一个控制台窗口**
// （Rust 默认编成 console 子系统，哪怕它是 GUI 程序）。
//
// 只在 **release** 里加（`not(debug_assertions)`）：
//   · 开发与 CI **需要**那个控制台 —— `--selftest` 的 `[m4]` 输出、
//     `--health` 的表格、panic 的回溯，全靠它（`rust.yml` 的门就是
//     `cargo run -p bt-app --bin bt-search -- --selftest`）。
//   · 交付给用户的 release 是 Slint GUI，双击不该弹黑框。
//
// ⚠️ 它必须是 **crate 级 inner attribute**，而且只能待在文件最前面
// （内部 doc 注释之后、任何 item 之前）。挪下去就编译不过。
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod config_store;
mod health;
mod highlight;
mod selftest;
mod source_import;
mod sources;
mod ui_model;

slint::include_modules!();

use std::cell::RefCell;
use std::collections::HashSet;
use std::rc::Rc;
use std::sync::OnceLock;

use bt_core::http::HttpClient;
use bt_downloaders::{self as downloaders, Config, Kind};
use bt_providers::aggregate::{self, SearchArgs};
use bt_providers::cardigann;
use bt_providers::maccms_json;
use bt_providers::pan;
use bt_providers::subs;

use bt_providers::video;
use bt_providers::{registry as provider_registry, Provider};
// ⚠️ `Model` 这个 trait 必须在作用域里：`VecModel` 的 `row_count` / `set_row_data`
// 是 **trait 方法**而不是固有方法 —— 少了它 CI 报
// `no method named row_count found for struct Rc<VecModel<..>>`（首轮 CI 就踩了）。
use slint::{Color, ComponentHandle, Model, ModelRc, VecModel};

use highlight::markup_to_styled;
use ui_model::{AppState, ChipData, MergeMode, RowData, SortKey, Tone, ViewRow};

// ---------------------------------------------------------------------------
// 进程级共享（都是 Send + Sync，可以安全地被后台任务借）
// ---------------------------------------------------------------------------

/// provider 的**工厂**：每次搜索调一遍，得到一个全新的实例。
///
/// ⚠️ **为什么是工厂而不是实例集合**（2026-10-16 定，见 AGENTS.md 遗留清单 #4）：
/// 要把「静态 17 家 + 运行期动态的」（Torznab / demo / 测试注入）并进**同一份**集合，
/// 就必须**拥有一份拷贝** —— 而 `Box<dyn Provider>` **不能 clone**。
/// 工厂每次现造，天然解决这件事；而 Torznab 本来就是"从存好的索引器配置**现造**一个
/// provider"，形态完全吻合。
pub type ProviderFactory = Box<dyn Fn() -> Box<dyn Provider> + Send + Sync>;

thread_local! {
    /// 运行期注入的 provider 工厂。
    ///
    /// ⚠️ 用 `thread_local` 而不是 `static`：注入只发生在 UI 线程（`--selftest` 与
    /// 真实启动都在主线程），而**集合本体**每次搜索现造、然后 move 进后台任务 ——
    /// 这里只存"怎么造"。
    ///
    /// ⚠️ 也正因为它不是 `OnceLock`，注入**可以重复**（旧版 `OnceLock::set` 第二次
    /// 会静默失败）。"运行期插入"本就该可重复 —— 那才是 Torznab 要的那个口子。
    static INJECTED: RefCell<Option<Vec<ProviderFactory>>> = const { RefCell::new(None) };

    /// **追加**进来的动态 provider 工厂（Torznab 索引器走这条）。
    ///
    /// ⚠️ 与 [`INJECTED`] 分开是有意的：
    ///   · `INJECTED` 是**替换**语义 —— `--selftest` 要的是"完全离线、只有假 provider"；
    ///   · 这里是**追加**语义 —— 静态 17 家照旧，另加用户配的索引器。
    /// 合成一条会让 `--selftest` 变成"假 provider + 真 Torznab"，那就不是离线测试了。
    static DYNAMIC: RefCell<Vec<ProviderFactory>> = const { RefCell::new(Vec::new()) };

    /// 用户**规则** provider 的工厂（`sources.json` 里 `adapter == html_rule` 的那些）。
    ///
    /// ⚠️ 与 `DYNAMIC` **分开**：那份被 Torznab 索引器独占，`apply_indexers` 会整体重建；
    /// 混在一起会让「加一条规则」和「加一个索引器」互相清空对方的 provider。
    static RULE_DYNAMIC: RefCell<Vec<ProviderFactory>> = const { RefCell::new(Vec::new()) };
}

/// **本次搜索要用的 provider 集合** —— 每次现造一份。
///
/// 注入了就用注入的（`--selftest` 要完全离线、确定性），否则用静态注册表那 17 家；
/// 最后**追加**动态的那些（Torznab 索引器）。
///
/// ⚠️ **只能在 UI 线程调**（它读 `thread_local`），拿到之后 move 进后台任务 ——
/// 在 `spawn` 的闭包里调会读到空的一份（那条规矩见 `start_search` 里的注释）。
fn provider_set() -> Vec<Box<dyn Provider>> {
    let mut all: Vec<Box<dyn Provider>> = INJECTED.with(|slot| match slot.borrow().as_ref() {
        Some(factories) => factories.iter().map(|f| f()).collect(),
        None => provider_registry::registry(),
    });
    // 追加：动态 provider 在静态那 17 家**之后**（JS 的 `list()` 也是这个顺序 ——
    // `[...REGISTRY, ...dynamicTorznabProviders()]`）
    DYNAMIC.with(|slot| {
        for f in slot.borrow().iter() {
            all.push(f());
        }
    });
    // 用户规则**排在最后**：它们最不可靠（用户手写、站点随时改版），
    // 排在后面能让首批结果先出来，不至于为了等一条坏规则拖住整个搜索。
    RULE_DYNAMIC.with(|slot| {
        for f in slot.borrow().iter() {
            all.push(f());
        }
    });
    all
}

/// **运行期追加**一个 provider 工厂（Torznab 的索引器走这条）。
///
/// 可重复调用：每个配置好的索引器调一次。⚠️ 同样**只能在 UI 线程**调。
fn add_dynamic_factory(factory: ProviderFactory) {
    DYNAMIC.with(|slot| slot.borrow_mut().push(factory));
}

/// 从注册表里挑出**可用的规则**并包成工厂。
///
/// 纯函数（不碰 thread_local），所以能单测。跳过的情况：
/// `enabled == false`、不是 BT、不是 `html_rule`、没有 `rule` 体、规则本身不合法
/// （`from_user_rule` 会再校验一次 —— 手改 `sources.json` 时可能已经不符合当前白名单）。
fn rule_factories(
    file: &sources::SourcesFile,
    stale: &std::collections::HashMap<String, usize>,
) -> Vec<ProviderFactory> {
    let mut out: Vec<ProviderFactory> = Vec::new();

    for s in &file.sources {
        if !s.enabled || s.kind != sources::Kind::Bt || s.adapter != sources::Adapter::HtmlRule {
            continue;
        }
        // 熔断：连续 `STALE_AFTER` 次空手就不再让这条规则参与搜索。
        // ⚠️ 这是**临时**停用，不是改配置 —— `sources.json` 里的 `enabled` 一个字都不动
        //（用户没关它，是它自己坏了；下一轮数据好转会自己回来）。
        if s.triggers_breaker(stale.get(&s.id).copied().unwrap_or(0)) {
            continue;
        }
        let Some(rule) = s.rule.as_ref() else {
            continue;
        };
        let Ok(def) = cardigann::from_user_rule(rule) else {
            // 存的时候校验过，之后白名单可能收紧 / 文件可能被手改坏 —— 静默跳过，
            // 不要因为一条坏规则让整个搜索起不来。
            continue;
        };

        let id = s.id.clone();
        let name = s.name.clone();
        out.push(Box::new(move || {
            Box::new(cardigann::RuleProvider::new(&id, &name, def.clone())) as Box<dyn Provider>
        }));
    }

    // 目录成员（Prowlarr）：定义必须在**缓存**里（用户点过一次「拉取」），否则跳过。
    // 不在 provider_set 里现拉 —— 那是每次搜索都发 80 个请求。
    for s in &file.sources {
        if !s.enabled
            || s.kind != sources::Kind::Bt
            || s.adapter != sources::Adapter::CardigannCatalog
        {
            continue;
        }
        let Some(url) = s.url.as_deref() else {
            continue;
        };
        let ver = sources::catalog_version(url);

        for m in sources::enabled_members(s) {
            let Some(text) = sources::cached_definition(&ver, &m.id) else {
                continue;
            };
            let Ok(def) = cardigann::parse_definition(&text) else {
                continue;
            };
            let Ok(def) = cardigann::validate_rule(def) else {
                continue;
            };

            // 熔断按**成员**判（不是整个目录）：80 个站里坏几个很正常
            let pid = format!("prowlarr:{}", m.id);
            if stale.get(&pid).copied().unwrap_or(0) >= health::STALE_AFTER {
                continue;
            }

            let name = m.name.clone();
            out.push(Box::new(move || {
                Box::new(cardigann::RuleProvider::new(&pid, &name, def.clone()))
                    as Box<dyn Provider>
            }));
        }
    }

    out
}

/// 重建规则工厂（`sources.json` 变了就调）。**只能在 UI 线程**。
fn rebuild_rule_providers(file: &sources::SourcesFile) {
    // 健康度是运行期事实：读一次 `health.jsonl`（≤5000 行，几毫秒）。
    // ⚠️ 只在启动与「导入/清空」时走这条路，不在每次搜索里读盘。
    // `summarize` 给的是 `(id, Stat)`，这里只要「最近连续空手几次」
    let stale: std::collections::HashMap<String, usize> = health::summarize(&health::read_all())
        .into_iter()
        .map(|(id, stat)| (id, stat.tail_empty))
        .collect();
    let factories = rule_factories(file, &stale);
    RULE_DYNAMIC.with(|slot| *slot.borrow_mut() = factories);
}

/// 清空所有动态工厂（`--selftest` 与"索引器列表变了 ⇒ 重建"都用）。
fn clear_dynamic_factories() {
    DYNAMIC.with(|slot| slot.borrow_mut().clear());
}

/// **按列表重建**动态工厂：先清空、再逐个加。
///
/// ⚠️ 每次**整套重建**，而不是"增删单个工厂"：`DYNAMIC` 里的工厂没有身份标识，
/// 增量维护迟早会留下**重复 id** —— 而重复 id 会让每站状态条互相覆盖
/// （`apply_report` 是按 id 找槽位的）。重建的代价是每次几个 `Box::new`，可以忽略。
fn rebuild_dynamic_factories(list: &[bt_torznab::IndexerConfig]) {
    clear_dynamic_factories();
    for cfg in list {
        let cfg = cfg.clone();
        add_dynamic_factory(Box::new(move || -> Box<dyn Provider> {
            Box::new(bt_torznab::TorznabProvider::new(cfg.clone()))
        }));
    }
}

/// **只有 `--selftest` 用**：把 provider 集合换成假的（离线、确定性）。
///
/// 传的是**工厂**：下次 `provider_set()` 现造一套全新的假 provider ——
/// 状态天然重置，也不会跨用例串味。
///
/// ⚠️ 同时清空 [`DYNAMIC`]：自检要的是**完全离线**，任何残留的动态索引器
/// 都会让它去发真请求（那就不再是自检了）。
fn install_registry(factories: Vec<ProviderFactory>) {
    DYNAMIC.with(|slot| slot.borrow_mut().clear());
    INJECTED.with(|slot| *slot.borrow_mut() = Some(factories));
}

fn http() -> &'static HttpClient {
    static HTTP: OnceLock<HttpClient> = OnceLock::new();
    HTTP.get_or_init(HttpClient::new)
}

/// tokio 运行时。
///
/// ## 🔴 这个函数是 M4 自查抓出来的一个**运行期 panic** 的修复
///
/// Slint 的事件循环线程**不在**任何 tokio 运行时上下文里。所以在回调里直接写
/// `tokio::spawn` 会在**第一次搜索时 panic**：
/// `there is no reactor running, must be called from the context of a Tokio 1.x runtime`。
/// **编译期发现不了**，CI 全绿也发现不了 —— 只有真跑起来才会炸。
///
/// 修法：自己持有运行时，用 [`spawn`] 而不是裸 `tokio::spawn`。
///
/// ⚠️ `enable_all()` 需要 tokio 的 `net` 特性才会打开 **IO driver**；
/// 少了它 reqwest 会在运行期报 "IO driver not enabled"（编译期同样不报）。
fn runtime() -> &'static tokio::runtime::Runtime {
    static RT: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
    RT.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            // 起不来就没法工作；这是启动期的环境性失败，不是可恢复的运行期路径。
            .expect("构建 tokio 运行时失败")
    })
}

/// 把任务丢到运行时上（替代裸 `tokio::spawn`）。
fn spawn<F>(f: F)
where
    F: std::future::Future<Output = ()> + Send + 'static,
{
    runtime().spawn(f);
}

// ---------------------------------------------------------------------------
// UI 线程上的状态
// ---------------------------------------------------------------------------

/// UI 侧的全部可变状态。**只在事件循环线程上访问** —— 所以可以放 `Rc`/`RefCell`。
struct UiState {
    app: AppState,
    /// 当前的 `.slint` 行模型。**增量 push**，不整块重建（否则滚动位置会被顶回去）。
    rows_model: Rc<VecModel<ResultRow>>,
    /// Video 模式的模型与权威数据。与 BT 的 rows 完全分开 —— 两种行不能互相替换。
    video_model: Rc<VecModel<VideoRow>>,
    video_items: Vec<video::VideoItem>,
    /// 封面图模式：0 列表缩略图 / 1 详情大图 / 2 关闭
    poster_mode: u8,
    /// 主题：0 Mocha / 1 Latte（落盘在 ui.json）
    theme_mode: i32,
    /// 关键词高亮开关（落盘；默认开）
    highlight: bool,
    /// 单站超时秒数（落盘；默认 10）
    timeout_secs: u64,
    /// 并发上限（落盘；默认 8）
    concurrency: usize,
    /// 已展开的合并组（key = infoHash 小写）。只在「可展开」模式下有意义。
    expanded: std::collections::HashSet<String>,
    /// 字幕站开关（落盘；默认三家全开）
    sub_subhd: bool,
    sub_assrt: bool,
    sub_zimuku: bool,
    /// Video 搜索的代数围栏（与 [`Self::search_gen`] 同一套理由）。
    video_gen: u64,
    /// Pan 模式（网盘）：独立的模型 + 权威数据 + 代数围栏。
    pan_model: Rc<VecModel<PanRow>>,
    pan_items: Vec<pan::PanItem>,
    pan_gen: u64,
    /// PanSou 实例列表（方案 A：外部服务；第一个是主，其余主备切换）。
    ///
    /// ⚠️ 从「单 URL + token」改成列表（2026-10-27）：PanSou 是本项目**唯一**的
    /// 外部依赖，一个地址挂了整个网盘模式就废了。见 `docs/DATA-SOURCES.md` §4。
    pansou: Vec<config_store::StoredPansou>,
    /// 用户导入的**在线影视 JSON 源**（`sources.json` 里 `adapter == maccms_json` 且启用的那些）。
    ///
    /// ⚠️ 与 `video::registry()` 那些编译期常量是两类东西：
    /// 这些来自用户配置，`id` / `name` 是运行时的 `String`，所以**不能**塞进
    /// `VideoProvider`（那 trait 的 `id()` / `name()` 返回 `&'static str`）。
    /// 搜索时它们是**额外的**一轮 `maccms_json::search_at`，与静态站并列。
    video_sources: Vec<maccms_json::JsonApiSite>,
    /// 数据源统一注册表（`sources.json`）。**权威副本在这里**，UI 只是它的镜像。
    sources: sources::SourcesFile,
    /// 本轮搜索的关键词（用来算高亮 markup）
    query: String,
    /// 高亮色。⚠️ 高亮是**烘进 markup** 的，所以换主题必须整体重建这里的 markup
    /// （M1 踩过的坑，见 AGENTS.md）。
    accent: String,
    downloader: Option<(Kind, Config)>,
    /// ⑤ 用户配的 Torznab 索引器。**权威副本**在这里（UI 只是它的镜像）——
    /// 加/删都走 [`apply_indexers`]，它同时负责"重建动态工厂 + 落盘 + 更新状态栏"。
    indexers: Vec<bt_torznab::IndexerConfig>,
    status: String,
    /// **搜索代数围栏**。每开一轮 +1；回报/收尾的闭包各自带一份开轮时的值，
    /// 不匹配就整个丢掉。
    ///
    /// ⚠️ 为什么要它：`accepted` 不受 `searching` 拦（用户可以回车再搜一次），
    /// 而 `begin_search` 会**清空** rows/chips。没有围栏时，**上一轮**迟到的回报会把旧结果
    /// 追加进已清空的列表，而且是用**新关键词**去高亮；它的收尾还会把新搜索的状态行与
    /// `has_more` 盖掉。
    search_gen: u64,
    /// 批量勾选的结果 —— **存 key 不存 idx**：排序/筛选会重编号 idx（同 push_row 的教训），
    /// key 才是这一行一生不变的标识。
    selected: HashSet<u64>,
    /// 目录定义正在拉取。
    ///
    /// 为什么需要：「拉取定义」是普通按钮，连点两下就是两个 `spawn` × 串行 80 个请求。
    /// 目录站（indexers.prowlarr.com）被这么打很容易限流，而 UI 上只会看到状态文字闪烁。
    catalog_pulling: bool,
    /// 本轮**已知结构不支持**的目录成员（键 `{ver}__{id}`）。
    ///
    /// 不落盘（`sources.json` 是用户配置，不塞运行期错误），但本会话内要记住 ——
    /// 否则每次点「拉取定义」都会重新下载并重新拒绝那几十个要登录 / 用 POST 的站。
    /// 「重拉全部」会清空它（站点可能改好了）。
    catalog_incompatible: HashSet<String>,
}

thread_local! {
    /// ⚠️ 必须是 thread-local：UI 状态不是 `Send`，而
    /// `slint::invoke_from_event_loop` 的回调要求 `Send + 'static`。
    /// 把状态放这儿，后台闭包就只需要捕获「拥有所有权的数据 + Weak 句柄」。
    static STATE: RefCell<UiState> = RefCell::new(UiState {
        app: AppState::new(),
        // `VecModel::from(vec![])` 而不是 `VecModel::default()` —— 后者不保证有实现，
        // 而 `From<Vec<T>>` 是 M1 spike 里已经用过的那条路径。
        rows_model: Rc::new(VecModel::from(Vec::new())),
        video_model: Rc::new(VecModel::from(Vec::new())),
        video_items: Vec::new(),
        poster_mode: 0,
        theme_mode: 0,
        highlight: true,
        timeout_secs: 10,
        concurrency: 8,
        expanded: std::collections::HashSet::new(),
        sub_subhd: true,
        sub_assrt: true,
        sub_zimuku: true,
        video_gen: 0,
        pan_model: Rc::new(VecModel::from(Vec::new())),
        pan_items: Vec::new(),
        pan_gen: 0,
        pansou: Vec::new(),
        video_sources: Vec::new(),
        sources: sources::SourcesFile::default(),
        query: String::new(),
        accent: "#f9e2af".to_string(),
        downloader: None,
        indexers: Vec::new(),
        status: "就绪".to_string(),
        search_gen: 0,
        selected: HashSet::new(),
        catalog_pulling: false,
        catalog_incompatible: HashSet::new(),
    });
}

/// 从 `Theme` global 里读高亮色，转成 `#rrggbb`（markup 里要用）。
///
/// ⚠️ 调色板只有一处来源（`.slint` 的 `Theme`），别在这儿写死颜色。
fn accent_hex(ui: &AppWindow) -> String {
    let c = ui.global::<Theme>().get_hl();
    format!("#{:02x}{:02x}{:02x}", c.red(), c.green(), c.blue())
}

/// `Tone` → 具体颜色（同样取自 `Theme`）。
fn tone_color(ui: &AppWindow, tone: Tone) -> slint::Color {
    let t = ui.global::<Theme>();
    match tone {
        Tone::Ok => t.get_ok(),
        Tone::Err => t.get_err(),
        Tone::Dim => t.get_sub(),
    }
}

/// 把界面偏好落盘（失败静默 —— 偏好丢了只是下次回默认，不该打扰用户）。
fn save_ui_prefs(st: &UiState) {
    let prefs = config_store::StoredUi {
        theme_mode: st.theme_mode,
        poster_mode: st.poster_mode as i32,
        highlight: st.highlight,
        sort: st.app.sort.id().to_string(),
        sort_asc: st.app.sort_asc,
        timeout_secs: st.timeout_secs,
        concurrency: st.concurrency,
        merge: st.app.merge.id().to_string(),
        sub_subhd: st.sub_subhd,
        sub_assrt: st.sub_assrt,
        sub_zimuku: st.sub_zimuku,
    };
    let _ = config_store::save_ui(&prefs);
}

/// 两套色表（Catppuccin Mocha / Latte）—— 取值来源是 `.slint` 的 `Theme` 默认值 + 这里。
///
/// ⚠️ `Theme` 的 property 因此必须是 **in-out**（原来写的是 `out` = 只读，
/// Rust 侧一个都 set 不进去）。
fn apply_theme(ui: &AppWindow, mode: i32) {
    let c = |hex: u32| Color::from_rgb_u8((hex >> 16) as u8, (hex >> 8) as u8, hex as u8);
    // 顺序与 `.slint` 里 `Theme` 的声明一致：
    // crust / mantle / base / surface0 / surface1 / dim / sub / subtext / text / mauve /
    // peach / green / blue / maroon / yellow / ok / err / hl / accent / bg / card
    // ⚠️ Latte 的 subtext 取 **subtext1 #5c5f77**（不是 subtext0 #6c6f85）：
    // 它压在 surface1 填的按钮底上，subtext0 只有 ≈3.1:1，亮色主题下 chips 与
    // 「展开/详情」的字几乎看不见（2026-12-04 真机确认）。subtext1 ≈4.9:1。
    // Mocha 那边本来就是 subtext1 #a6adc8（≈4.9:1），不需要动。
    let p: [u32; 21] = if mode == 0 {
        [
            0x11111b, 0x181825, 0x1e1e2e, 0x313244, 0x45475a, 0x585b70, 0x7f849c, 0xa6adc8,
            0xcdd6f4, 0xcba6f7, 0xfab387, 0xa6e3a1, 0x89b4fa, 0xeba0ac, 0xf9e2af, 0xa6e3a1,
            0xf38ba8, 0xf9e2af, 0x89b4fa, 0x11111b, 0x181825,
        ]
    } else {
        [
            0xdce0e8, 0xe6e9ef, 0xeff1f5, 0xccd0da, 0xbcc0cc, 0x9ca0b0, 0x8c8fa1, 0x5c5f77,
            0x4c4f69, 0x8839ef, 0xfe640b, 0x40a02b, 0x1e66f5, 0xe64553, 0xdf8e1d, 0x40a02b,
            0xd20f39, 0xdf8e1d, 0x1e66f5, 0xdce0e8, 0xe6e9ef,
        ]
    };
    let t = ui.global::<Theme>();
    t.set_crust(c(p[0]));
    t.set_mantle(c(p[1]));
    t.set_base(c(p[2]));
    t.set_surface0(c(p[3]));
    t.set_surface1(c(p[4]));
    t.set_dim(c(p[5]));
    t.set_sub(c(p[6]));
    t.set_subtext(c(p[7]));
    t.set_text(c(p[8]));
    t.set_mauve(c(p[9]));
    t.set_peach(c(p[10]));
    t.set_green(c(p[11]));
    t.set_blue(c(p[12]));
    t.set_maroon(c(p[13]));
    t.set_yellow(c(p[14]));
    t.set_ok(c(p[15]));
    t.set_err(c(p[16]));
    t.set_hl(c(p[17]));
    t.set_accent(c(p[18]));
    t.set_bg(c(p[19]));
    t.set_card(c(p[20]));
    ui.set_theme_mode(mode);
    STATE.with(|s| s.borrow_mut().theme_mode = mode);
}

/// 切主题（Mocha ⇄ Latte）。**在 UI 线程调用**。
///
/// 三件事：换色表 → 用新 accent **就地**重算每行的 `title_markup` → 重灌右栏的文字色。
/// ⚠️ 行必须逐条 `set_row_data`：整块重建模型会把滚动位置打回顶部
/// （`rebuild_rows_model` 的注释里那条规矩就是为这个写的）。
fn toggle_theme(ui: &AppWindow) {
    let mode = if ui.get_theme_mode() == 0 { 1 } else { 0 };
    apply_theme(ui, mode);
    let accent = accent_hex(ui);

    STATE.with(|s| {
        let mut st = s.borrow_mut();
        st.accent = accent;
        // 先把两份值拷出来：本机没有编译器，别让 `&mut st.app` 和 `&st.query` 同时活着
        let query = st.query.clone();
        let accent_now = st.accent.clone();
        st.app.rehighlight(&query, &accent_now);
        // 先整批算完再写模型 —— 与 `rebuild_rows_model` 同一形状（借用在那次 collect 就结束）
        let rebuilt = build_model(&st);
        for (pos, row) in rebuilt.into_iter().enumerate() {
            st.rows_model.set_row_data(pos, row);
        }
        st.status = match mode {
            0 => "主题：暗色（Mocha）".to_string(),
            _ => "主题：亮色（Latte）".to_string(),
        };
        ui.set_status_text(st.status.clone().into());
    });
    // chips / 站点开关 / 统计卡的文字颜色都取自 Theme ⇒ 重新灌一遍
    STATE.with(|s| {
        let st = s.borrow();
        sync_small(ui, &st);
        save_ui_prefs(&st);
    });
}

thread_local! {
    /// 已解码的封面（key = URL）。**只活在 UI 线程** —— `slint::Image` 不是 `Send`
    /// （首轮 CI 就撞在这：`*mut ()` cannot be sent between threads）。
    /// 不落盘是有意的，见 docs/UI-SPEC.md §5.1。
    static POSTER_CACHE: std::cell::RefCell<std::collections::HashMap<String, slint::Image>> =
        std::cell::RefCell::new(std::collections::HashMap::new());
}

/// 原始字节缓存（key = URL）。**可以跨线程**（`Vec<u8>` 是 `Send`），
/// 免得切档 / 重开详情时把同一张图再下一遍。
fn poster_bytes() -> &'static std::sync::Mutex<std::collections::HashMap<String, Vec<u8>>> {
    static CACHE: std::sync::OnceLock<
        std::sync::Mutex<std::collections::HashMap<String, Vec<u8>>>,
    > = std::sync::OnceLock::new();
    CACHE.get_or_init(Default::default)
}

/// 缓存里已有的图（**UI 线程**）。
fn cached_poster(url: &str) -> Option<slint::Image> {
    POSTER_CACHE.with(|c| c.borrow().get(url).cloned())
}

/// 字节 → 图（带缓存）。**UI 线程**：`Image` 不能跨线程搬。
fn decode_poster(url: &str, bytes: &[u8]) -> Option<slint::Image> {
    if let Some(img) = cached_poster(url) {
        return Some(img);
    }
    let img = slint::Image::load_from_data(bytes, None).ok()?;
    POSTER_CACHE.with(|c| c.borrow_mut().insert(url.to_string(), img.clone()));
    Some(img)
}

/// 一张封面要灌到哪儿。
#[derive(Clone, Copy)]
enum PosterTarget {
    /// 视频列表第 idx 行
    Row(i32),
    /// 视频「详情大图」面板
    Detail,
}

/// 后台**只下载字节**，解码与写模型都在 UI 线程（`Image` 不是 `Send`）。
///
/// 失败**静默**：图缺失只是没图，不该在状态栏刷错误。
fn spawn_poster(weak: slint::Weak<AppWindow>, gen: u64, url: String, target: PosterTarget) {
    spawn(async move {
        let cached = poster_bytes()
            .lock()
            .ok()
            .and_then(|m| m.get(&url).cloned());
        let bytes = match cached {
            Some(b) => b,
            None => {
                let res = http().get_bytes(&url, None).await;
                let Some(b) = res.bytes else { return };
                if let Ok(mut m) = poster_bytes().lock() {
                    m.insert(url.clone(), b.clone());
                }
                b
            }
        };
        let _ = slint::invoke_from_event_loop(move || {
            let Some(ui) = weak.upgrade() else { return };
            let Some(image) = decode_poster(&url, &bytes) else {
                return;
            };
            match target {
                PosterTarget::Row(idx) => STATE.with(|s| {
                    let mut st = s.borrow_mut();
                    // 代数围栏：上一轮的图不能写进新列表
                    if st.video_gen != gen {
                        return;
                    }
                    let pos = idx as usize;
                    if let Some(mut row) = st.video_model.row_data(pos) {
                        row.poster = image;
                        st.video_model.set_row_data(pos, row);
                    }
                }),
                PosterTarget::Detail => ui.set_vdetail_poster(image),
            }
        });
    });
}

/// 设置里改「单站超时」。范围夹在 3–120 秒（默认 10 = 现状）。
///
/// 改的是 `bt_core::http` 的**全局默认**，下一次请求就生效 —— 不需要重启。
fn apply_timeout(ui: &AppWindow) {
    let raw = ui.get_adv_timeout().to_string();
    let Ok(secs) = raw.trim().parse::<u64>() else {
        ui.set_status_text("超时得填整数秒（3–120）".into());
        return;
    };
    let secs = secs.clamp(3, 120);
    bt_core::http::set_default_timeout(std::time::Duration::from_secs(secs));
    ui.set_adv_timeout(secs.to_string().into());
    STATE.with(|s| {
        let mut st = s.borrow_mut();
        st.timeout_secs = secs;
        st.status = format!("单站超时：{secs} 秒");
        ui.set_status_text(st.status.clone().into());
        save_ui_prefs(&st);
    });
}

/// 展开 / 收起一个合并组（参数是组头的 idx）。只有「可展开」模式下有效。
///
/// ⚠️ 展开改变**行数** ⇒ 整块重建模型（这时列表本来就在变，滚动位置没有意义）。
fn toggle_group(ui: &AppWindow, idx: i32) {
    STATE.with(|s| {
        let mut st = s.borrow_mut();
        let Some((_, v, _)) = model_pos(&st, |v| st.app.rows[v.leader].idx == idx) else {
            return;
        };
        let Some(hash) = group_hash(&st, &v) else {
            return;
        };
        if !st.expanded.remove(&hash) {
            st.expanded.insert(hash);
        }
        rebuild_rows_model(ui, &mut st);
    });
}

/// 设置里切合并方式：off / merged / expandable。默认 off（= 现状）。
///
/// ⚠️ 合并方式一变，**行集合就变了** ⇒ 详情面板会指着旧 idx，必须先收起；
/// 行模型整块重建（合并本身就改变了行数，滚动位置没有意义）。
fn pick_merge_mode(ui: &AppWindow, id: String) {
    let Some(mode) = MergeMode::parse(&id) else {
        return;
    };
    close_detail(ui);
    STATE.with(|s| {
        let mut st = s.borrow_mut();
        st.app.merge = mode;
        ui.set_merge_mode(id.clone().into());
        rebuild_rows_model(ui, &mut st);
        st.status = match mode {
            MergeMode::Off => "合并：关（一站一行）".to_string(),
            MergeMode::Merged => "合并：开（同资源合成一行）".to_string(),
            MergeMode::Expandable => "合并：可展开（展开 UI 下一版接入）".to_string(),
        };
        ui.set_status_text(st.status.clone().into());
        save_ui_prefs(&st);
    });
}

/// 设置里开关某个字幕站（默认三家全开 = 加这个开关之前的行为）。
///
/// 只影响详情面板里「找字幕」那一排按钮 —— 不涉及搜索、不影响已有结果。
fn pick_sub_site(ui: &AppWindow, id: String) {
    STATE.with(|s| {
        let mut st = s.borrow_mut();
        let on = match id.as_str() {
            "subhd" => {
                st.sub_subhd = !st.sub_subhd;
                st.sub_subhd
            }
            "assrt" => {
                st.sub_assrt = !st.sub_assrt;
                st.sub_assrt
            }
            "zimuku" => {
                st.sub_zimuku = !st.sub_zimuku;
                st.sub_zimuku
            }
            _ => return,
        };
        st.status = format!("字幕站 {id}：{}", if on { "开" } else { "关" });
        ui.set_status_text(st.status.clone().into());
        ui.set_sub_subhd(st.sub_subhd);
        ui.set_sub_assrt(st.sub_assrt);
        ui.set_sub_zimuku(st.sub_zimuku);
        save_ui_prefs(&st);
    });
}

/// 设置里切并发档位（4 / 8 / 16，夹在 1–32）。默认 8 = 现状。
fn pick_concurrency(ui: &AppWindow, n: i32) {
    let n = (n as usize).clamp(1, 32);
    bt_providers::aggregate::set_max_concurrent(n);
    ui.set_concurrency(n as i32);
    STATE.with(|s| {
        let mut st = s.borrow_mut();
        st.concurrency = n;
        st.status = format!("并发：{n} 路");
        ui.set_status_text(st.status.clone().into());
        save_ui_prefs(&st);
    });
}

/// 设置里开关「关键词高亮」。默认**开**（= 加这个开关之前的行为）。
///
/// 高亮是烘进 markup 的 ⇒ 关/开都要**就地**重算所有行（同切主题的那条路）。
fn pick_highlight(ui: &AppWindow, on: bool) {
    let accent = accent_hex(ui);
    ui.set_highlight(on);
    STATE.with(|s| {
        let mut st = s.borrow_mut();
        st.highlight = on;
        let query = if on { st.query.clone() } else { String::new() };
        st.app.rehighlight(&query, &accent);
        let rebuilt = build_model(&st);
        for (pos, row) in rebuilt.into_iter().enumerate() {
            st.rows_model.set_row_data(pos, row);
        }
        st.status = if on {
            "关键词高亮：开".to_string()
        } else {
            "关键词高亮：关".to_string()
        };
        ui.set_status_text(st.status.clone().into());
        save_ui_prefs(&st);
    });
}

/// 视频行的「详情」：填面板 + 拉大图。**在 UI 线程调用**。
fn open_video_detail(ui: &AppWindow, idx: i32) {
    let (item, gen, mode) = STATE.with(|s| {
        let st = s.borrow();
        (
            st.video_items.get(idx as usize).cloned(),
            st.video_gen,
            st.poster_mode,
        )
    });
    let Some(item) = item else { return };

    // 与 BT 的详情面板互斥（两块都占右栏）
    close_detail(ui);
    ui.set_vdetail_idx(idx);
    ui.set_vdetail_title(item.title.clone().into());
    ui.set_vdetail_meta(format!("在线影视 · {}", video_site_name(&item.provider)).into());
    ui.set_vdetail_poster(slint::Image::default());
    ui.set_vdetail_open(true);

    if mode != 2 {
        if let Some(url) = item.poster.clone() {
            spawn_poster(ui.as_weak(), gen, url, PosterTarget::Detail);
        }
    }
}

/// 设置里切「封面图」：0 列表缩略图 / 1 详情大图 / 2 关闭。
fn pick_poster_mode(ui: &AppWindow, mode: i32) {
    let mode = mode.clamp(0, 2) as u8;
    ui.set_poster_mode(mode as i32);
    let thumb = mode == 0;
    STATE.with(|s| {
        let mut st = s.borrow_mut();
        st.poster_mode = mode;
        // 已有行**就地**改 `show-poster`（重建模型会把滚动位置打回顶部）
        for pos in 0..st.video_model.row_count() {
            if let Some(mut row) = st.video_model.row_data(pos) {
                row.show_poster = thumb;
                st.video_model.set_row_data(pos, row);
            }
        }
        st.status = match mode {
            0 => "封面图：列表缩略图".to_string(),
            1 => "封面图：详情大图（点行上的「详情」）".to_string(),
            _ => "封面图：已关闭".to_string(),
        };
        ui.set_status_text(st.status.clone().into());
        save_ui_prefs(&st);
    });
}

/// provider id → 展示名（与 `video::registry()` 的 `name()` 一致）。
///
/// ⚠️ 这里刻意不查 registry：`VideoItem.provider` 是 id，而 UI 每行都要显示名字；
/// 查一次 registry 会为每一行造一遍 Box。三家的映射写死更省，也与注册表有测试钉住。
fn video_site_name(id: &str) -> &'static str {
    match id {
        "appmovie" => "APP影院",
        "dbku" => "独播库",
        "didahd" => "嘀嗒影视",
        _ => "在线影视",
    }
}

/// `VideoItem` → `.slint` 的 `VideoRow`。
fn to_video_row(idx: usize, item: &video::VideoItem, show_poster: bool) -> VideoRow {
    VideoRow {
        idx: idx as i32,
        title: item.title.clone().into(),
        meta: "在线影视 · 点击打开原站".to_string().into(),
        provider: video_site_name(&item.provider).to_string().into(),
        // 图由 `spawn_poster` 在后台填；先给空图，UI 上垫着占位方块
        poster: slint::Image::default(),
        show_poster,
    }
}

/// 网盘类型 → 展示名。
fn pan_type_label(t: &str) -> &'static str {
    match t {
        "quark" => "夸克",
        "baidu" => "百度",
        "aliyun" => "阿里",
        "uc" => "UC",
        "115" => "115",
        "pikpak" => "PikPak",
        "xunlei" => "迅雷",
        "123" => "123",
        "tianyi" => "天翼",
        "guangya" => "光雅",
        "mobile" => "移动",
        "magnet" => "磁力",
        "ed2k" => "ED2K",
        _ => "网盘",
    }
}

/// `PanItem` → `.slint` 的 `PanRow`。
fn to_pan_row(idx: usize, item: &pan::PanItem) -> PanRow {
    let label = pan_type_label(&item.pan_type);
    PanRow {
        idx: idx as i32,
        title: item.title.clone().into(),
        meta: match &item.code {
            Some(c) => format!("{label} · 提取码 {c}"),
            None => format!("{label} · 无提取码"),
        }
        .into(),
        provider: label.to_string().into(),
    }
}

/// `RowData` → `.slint` 的 `ResultRow`。
///
/// ⚠️ `title_markup` 在这里才从 markdown 串变成 `StyledText` ——
/// 转换必须发生在 UI 线程（`StyledText` 是 UI 侧的东西），
/// 而 markdown 串本身在 `ui_model` 里就能算、能单测。
fn to_slint_row(r: &RowData, selected: &HashSet<u64>) -> ResultRow {
    ResultRow {
        idx: r.idx,
        selected: selected.contains(&r.key),
        title_markup: markup_to_styled(&r.title_markup),
        title_plain: r.title_plain.clone().into(),
        meta: r.meta.clone().into(),
        provider: r.provider.clone().into(),
        // 单行（不合并）没有徽章、不在展开态、也不是子行
        sources_label: "".into(),
        expanded: false,
        is_source: false,
        seeds: r.seeds,
        leechers: r.leechers,
        action_label: r.action.label().into(),
    }
}

/// `ViewRow`（合并后的视图）→ `.slint` 的 `ResultRow`。
///
/// 组头用的是 **leader**（组内做种最多的那条）的标题/大小/磁力 —— 这是
/// `ui_model::view_rows` 定下的规则，这里只负责搬运。
fn to_slint_row_v(v: &ViewRow, st: &UiState, expanded: bool) -> ResultRow {
    let r = &st.app.rows[v.leader];
    ResultRow {
        idx: r.idx,
        selected: st.selected.contains(&r.key),
        title_markup: markup_to_styled(&r.title_markup),
        title_plain: r.title_plain.clone().into(),
        meta: r.meta.clone().into(),
        provider: r.provider.clone().into(),
        sources_label: if v.count() > 1 {
            format!("{} 个来源", v.count()).into()
        } else {
            "".into()
        },
        expanded,
        is_source: false,
        seeds: r.seeds,
        leechers: r.leechers,
        action_label: r.action.label().into(),
    }
}

/// 展开后插进来的**来源子行**：站名 + 做种 + 自己的磁力（推送就推这一条）。
fn to_slint_row_source(r: &RowData, st: &UiState) -> ResultRow {
    ResultRow {
        idx: r.idx,
        selected: st.selected.contains(&r.key),
        title_markup: markup_to_styled(&r.title_markup),
        title_plain: r.title_plain.clone().into(),
        meta: r.meta.clone().into(),
        provider: r.provider.clone().into(),
        sources_label: "".into(),
        expanded: false,
        is_source: true,
        seeds: r.seeds,
        leechers: r.leechers,
        action_label: r.action.label().into(),
    }
}

/// 这一组展开着吗（只有「可展开」模式 + 组里有多个来源 + 该 hash 在集合里）。
fn group_expanded(st: &UiState, v: &ViewRow) -> bool {
    if st.app.merge != MergeMode::Expandable || v.count() < 2 {
        return false;
    }
    group_hash(st, v).is_some_and(|h| st.expanded.contains(&h))
}

/// 组的分组键（infoHash 小写）。没有 hash 的组永远不可展开。
fn group_hash(st: &UiState, v: &ViewRow) -> Option<String> {
    st.app.rows[v.leader]
        .info_hash
        .as_deref()
        .map(str::trim)
        .filter(|h| !h.is_empty())
        .map(|h| h.to_ascii_lowercase())
}

/// 把合并视图**展平**成 `.slint` 模型行（可展开模式下会插入子行）。
fn build_model(st: &UiState) -> Vec<ResultRow> {
    let mut out = Vec::new();
    for v in st.app.view_rows() {
        let expanded = group_expanded(st, &v);
        out.push(to_slint_row_v(&v, st, expanded));
        if expanded {
            // 跳过 leader —— 组头那行显示的就是它
            for &i in v.sources.iter().skip(1) {
                out.push(to_slint_row_source(&st.app.rows[i], st));
            }
        }
    }
    out
}

/// 模型里的下标（跳过展开组插进来的子行）。同时把那一组带回来。
fn model_pos(st: &UiState, pred: impl Fn(&ViewRow) -> bool) -> Option<(usize, ViewRow, bool)> {
    let mut pos = 0usize;
    for v in st.app.view_rows() {
        let expanded = group_expanded(st, &v);
        if pred(&v) {
            return Some((pos, v, expanded));
        }
        pos += 1 + if expanded { v.count() - 1 } else { 0 };
    }
    None
}

/// `RowData` → 详情面板（屏 03）的扁平属性。
///
/// ⚠️ 只取 `RowData` 里**已有的原始字段**（`magnet` / `info_hash` / `detail_url`），
/// 不从 `meta` 反解 —— `meta` 是给人看的格式化文本（见 ui_model 的注释）。
/// 磁力可能为空：那 6 家要惰性解析，空串就照空串显示，不编造。
fn show_detail(ui: &AppWindow, r: &crate::ui_model::RowData) {
    ui.set_detail_open(true);
    ui.set_detail_idx(r.idx);
    ui.set_detail_title(r.title_plain.clone().into());
    ui.set_detail_meta(r.meta.clone().into());
    ui.set_detail_provider(r.provider.clone().into());
    ui.set_detail_seeds(r.seeds);
    ui.set_detail_leechers(r.leechers);
    // 屏 03 的 2×2 指标（大小 / 文件数）—— 值在 `ui_model` 里就算好了
    ui.set_detail_size(r.size_text.clone().into());
    ui.set_detail_files(r.files_text.clone().into());
    ui.set_detail_infohash(r.info_hash.clone().unwrap_or_default().into());
    ui.set_detail_magnet(r.magnet.clone().unwrap_or_default().into());
    ui.set_detail_url(r.detail_url.clone().unwrap_or_default().into());
    ui.set_detail_action(r.action.label().into());
}

/// 关详情面板。新搜索 / 重排 / 关按钮都要调 —— 否则详情还指着旧 `idx`，
/// 而重排会重编号 `idx`（同 `push_row` 里那条 key vs idx 的教训）。
fn close_detail(ui: &AppWindow) {
    ui.set_detail_open(false);
}

fn to_slint_chip(ui: &AppWindow, c: &ChipData) -> ProviderChip {
    ProviderChip {
        id: c.id.clone().into(),
        name: c.name.clone().into(),
        glyph: c.glyph.into(),
        detail: c.detail.clone().into(),
        tone: tone_color(ui, c.tone),
    }
}

/// 把状态条与计数（**小**的两块）整块同步给 UI；行则增量 push。
/// ③ `.slint` 的 `SiteToggle` 要 color，而 `SiteData` 只给 bool —— 在这一层映射
/// （与 `to_slint_chip` 同一套做法：颜色只在 `.slint` 的 `Theme` 里定义一次）。
fn to_slint_site(ui: &AppWindow, s: &crate::ui_model::SiteData) -> SiteToggle {
    let g = ui.global::<Theme>();
    SiteToggle {
        id: s.id.clone().into(),
        label: s.label().into(),
        tone: if s.on { g.get_ok() } else { g.get_sub() },
    }
}

/// 目录成员的开关行。复用 `SiteToggle`：没有专门的成员结构体，
/// ✓/✗ 直接放在 label 里（列表行本来就只渲染一个文字）。
fn to_member_rows(ui: &AppWindow, file: &sources::SourcesFile) -> Vec<SiteToggle> {
    let g = ui.global::<Theme>();
    let mut out = Vec::new();

    for e in &file.sources {
        if e.adapter != sources::Adapter::CardigannCatalog {
            continue;
        }
        for m in &e.members {
            out.push(SiteToggle {
                id: m.id.clone().into(),
                label: format!("{} {}", if m.enabled { "✓" } else { "✗" }, m.name).into(),
                tone: if m.enabled { g.get_ok() } else { g.get_sub() },
            });
        }
    }
    out
}

fn refresh_member_rows(ui: &AppWindow, file: &sources::SourcesFile) {
    ui.set_members(ModelRc::from(Rc::new(VecModel::from(to_member_rows(
        ui, file,
    )))));
}

/// 切换一个目录成员的开关（改 `sources.json` 里的 `members[].enabled`）。
fn toggle_member(ui: &AppWindow, id: &str) {
    let mut file = STATE.with(|s| s.borrow().sources.clone());
    let mut hit = false;
    let mut now_on = false;

    for e in file.sources.iter_mut() {
        if e.adapter != sources::Adapter::CardigannCatalog {
            continue;
        }
        if let Some(m) = e.members.iter_mut().find(|m| m.id == id) {
            m.enabled = !m.enabled;
            now_on = m.enabled;
            hit = true;
            break;
        }
    }

    if !hit {
        ui.set_catalog_status(format!("没找到成员 {id}").into());
        return;
    }

    let msg = match sources::save(&file) {
        Ok(()) => {
            apply_sources_state(ui, file);
            // 打开了但还没缓存 ⇒ 明确告诉用户下一步点哪，否则他会以为没生效
            let ver = STATE.with(|s| {
                s.borrow()
                    .sources
                    .sources
                    .iter()
                    .find(|e| e.adapter == sources::Adapter::CardigannCatalog)
                    .and_then(|e| e.url.as_deref())
                    .map(sources::catalog_version)
                    .unwrap_or_default()
            });
            if now_on && sources::cached_definition(&ver, id).is_none() {
                format!("已启用 {id} —— 点「拉取定义」后才会参与搜索")
            } else {
                format!("{} {id}", if now_on { "已启用" } else { "已停用" })
            }
        }
        Err(e) => format!("保存失败：{e}"),
    };

    ui.set_catalog_status(msg.clone().into());
    STATE.with(|s| s.borrow_mut().status = msg.clone());
    ui.set_status_text(msg.into());
}

/// #1 `.slint` 的 `Chip`（排序键 / 分类）—— 文案已经在 `ui_model` 里算好了，这里只搬运。
fn to_slint_chip_row(c: &crate::ui_model::Chip) -> Chip {
    Chip {
        id: c.id.clone().into(),
        label: c.label.clone().into(),
    }
}

/// 把 `st.app` 的**视图**整块重建进 Slint 模型。
///
/// ⚠️ 这与搜索中的「增量 push」是两回事：那条规矩（别整块重建）是为了**保住用户的
/// 滚动位置**；而排序 / 筛选**本来就是重排列表**，滚动位置没有意义了。
/// 另外排序会**重编号 `idx`**（见 `ui_model::sort_rows`），所以必须整块重建 ——
/// 只更新现有行的内容会让 `idx` 和显示对不上，点一行会推错东西。
fn rebuild_rows_model(ui: &AppWindow, st: &mut UiState) {
    let view = build_model(st);
    st.rows_model = Rc::new(VecModel::from(view));
    ui.set_rows(ModelRc::from(st.rows_model.clone()));
}

fn sync_small(ui: &AppWindow, st: &UiState) {
    let chips: Vec<ProviderChip> = st.app.chips.iter().map(|c| to_slint_chip(ui, c)).collect();
    ui.set_providers(ModelRc::from(Rc::new(VecModel::from(chips))));
    // ③ 站点开关（只有 16 行，整块重建模型是安全的 —— 那条「别整块重建」的规矩
    //    是为 300 行的结果列表定的，重建立刻会重置用户的滚动位置，这里不会）。
    let sites: Vec<SiteToggle> = st.app.sites.iter().map(|s| to_slint_site(ui, s)).collect();
    ui.set_sites(ModelRc::from(Rc::new(VecModel::from(sites))));
    // #1 排序键与分类 chip（也都是小列表，整块重建安全）
    let sorts: Vec<Chip> = st.app.sort_chips().iter().map(to_slint_chip_row).collect();
    ui.set_sorts(ModelRc::from(Rc::new(VecModel::from(sorts))));
    let cats: Vec<Chip> = st.app.cat_chips().iter().map(to_slint_chip_row).collect();
    ui.set_cats(ModelRc::from(Rc::new(VecModel::from(cats))));
    // ⚠️ `total` 报的是**视图**条数（屏幕上真有几行），不是 `rows.len()` ——
    // 筛选状态下两者不同，显示后者会让用户以为筛坏了。
    // Video 模式下报 video_items 的长度（两个模型互不相干）。
    let total = match ui.get_mode() {
        1 => st.video_items.len(),
        2 => st.pan_items.len(),
        _ => st.app.view_rows().len(),
    };
    ui.set_total(total as i32);
    // 非 BT 模式下 BT 的 chips/分页不该覆盖当前模式的状态。
    if ui.get_mode() == 0 {
        ui.set_searching(st.app.chips.iter().any(|c| c.tone == Tone::Dim));
        ui.set_status_text(st.status.clone().into());
        // ① 分页。
        // ⚠️ `max(1)`：`AppState::page` 的默认值是 0（`derive(Default)`），
        // 而页码语义是「1 起」。第一次搜索之前页面就是 0 ⇒ 界面上会显示「第 0 页 · 下一页」，
        // 看起来像搜坏了（2026-12-04 真机切主题时看到）。
        ui.set_page(st.app.page.max(1) as i32);
        ui.set_has_more(st.app.has_more);
    }

    // ---- 屏 01 右栏三卡 ----
    // 引擎扫描：`done` = 已经有结论的家数（tone 不再是「进行中」）
    let chips_total = st.app.chips.len();
    let done = st.app.chips.iter().filter(|c| c.tone != Tone::Dim).count();
    let ok = st.app.chips.iter().filter(|c| c.tone == Tone::Ok).count();
    let failed = chips_total.saturating_sub(ok);
    ui.set_scan_total(chips_total as i32);
    ui.set_scan_done(done as i32);
    // `.slint` 那边是 `parent.width * progress`，所以这里给 0.0~1.0
    ui.set_scan_progress(if chips_total == 0 {
        0.0
    } else {
        done as f32 / chips_total as f32
    });
    ui.set_scan_note(
        if chips_total == 0 {
            "还没有搜过".to_string()
        } else if done < chips_total {
            format!("还剩 {} 家返回中 · {failed} 失败", chips_total - done)
        } else {
            format!("{ok} 家返回 {} 条 · {failed} 失败", st.app.rows.len())
        }
        .into(),
    );
    // 本次统计（命中 / 去重 / 失败）。耗时**不在这里** —— 它只在收尾那一刻知道。
    ui.set_stats_hits(st.app.rows.len() as i32);
    ui.set_stats_dedup(st.app.dedup_dropped() as i32);
    ui.set_stats_fail((st.app.net_failures + st.app.site_failures) as i32);
    // 下载器卡：`Kind` 只有 id，展示名在这里映射
    ui.set_downloader_name(downloader_label(&ui.get_downloader_kind()).into());
}

/// 下载器 id → 屏 01「下载器」卡上显示的展示名。
fn downloader_label(kind: &str) -> String {
    match kind {
        "qbittorrent" => "qBittorrent".to_string(),
        "transmission" => "Transmission".to_string(),
        "aria2" => "aria2 / Motrix".to_string(),
        "gopeed" => "Gopeed".to_string(),
        other => other.to_string(),
    }
}

// ---------------------------------------------------------------------------
// 搜索
// ---------------------------------------------------------------------------

/// 开始一轮搜索。**在 UI 线程调用**。
///
/// ① `page` 由调用方给：首次搜索是 1，「下一页」是当前页 + 1。
/// ③ 参与搜索的站点来自 UI 的站点开关；**一个都没勾时直接不发搜索**。
fn start_search(ui: &AppWindow, query: String, page: u32) {
    let weak = ui.as_weak();
    let accent = accent_hex(ui);
    // 屏 03：新搜索一律收起详情（旧行可能已经不在结果里了）
    close_detail(ui);
    // 新搜索 = 新的一批行（key 重新发号），勾选没有继承的意义
    STATE.with(|s| s.borrow_mut().selected.clear());
    ui.set_selected_count(0);
    // 屏 01「本次统计」的耗时：上一轮的数不能留在这儿
    ui.set_stats_elapsed("—".into());

    // ③ 先看用户勾了哪些。`None` = 全勾（不筛选）—— 与 JS 同口径。
    let (picked, none) = STATE.with(|s| {
        let st = s.borrow();
        (st.app.selected_providers(), st.app.none_selected())
    });
    if none {
        STATE.with(|s| {
            let mut st = s.borrow_mut();
            st.status = "一个站点都没勾选 —— 至少勾一家再搜".to_string();
            sync_small(ui, &st);
        });
        return;
    }

    // ⚠️ **每次搜索现造一份** provider 集合（#4：这样 Torznab / demo / 测试注入才
    // 能并进来）。它之后要 **move 进后台任务**，所以筛选必须**先在本线程做完**。
    let providers = provider_set();

    // 目标 = 与聚合层**同一套**筛选逻辑（别在这儿重写一遍）
    let args = SearchArgs {
        providers: picked.as_deref(),
        page,
        browse: false,
    };
    let targets: Vec<(String, String)> = aggregate::resolve_targets(&providers, &args)
        .iter()
        .map(|p| (p.id().to_string(), p.name().to_string()))
        .collect();

    // ③ 站点开关列表要显示**全部**站点，不是筛选后的那些 ——
    // 否则用户取消勾选后，那一家就从列表里消失了、再也勾不回来。
    // 同样复用 `resolve_targets`（不另写一套"全部启用站点"的筛选）。
    let all: Vec<(String, String)> = aggregate::resolve_targets(
        &providers,
        &SearchArgs {
            providers: None,
            page: 1,
            browse: false,
        },
    )
    .iter()
    .map(|p| (p.id().to_string(), p.name().to_string()))
    .collect();

    // ⚠️ 空目标要在 `begin_search` **之前**拦：`begin_search` 会清空 rows ——
    // 先清再报错的话，「第 1 页有结果 + 取消勾选全部 paginated 站 + 点下一页」会把
    // 屏幕上的第 1 页结果清光，只留一句「没有可用的站点」（用户的东西被自己弄没了）。
    if targets.is_empty() {
        STATE.with(|s| {
            let mut st = s.borrow_mut();
            st.status = "没有可用的站点（可能都取消勾选了）—— 结果保持不变".to_string();
            sync_small(ui, &st);
        });
        return;
    }

    let my_gen = STATE.with(|s| {
        let mut st = s.borrow_mut();
        st.app.begin_search(&targets);
        // 新搜索没有「展开态」可继承（组都换了一批）
        st.expanded.clear();
        st.app.set_page(page);
        st.app.sync_sites(&all);
        // #1 ⚠️ 新搜索**清掉分类筛选**：旧筛选（比如「电影」）配上新结果很可能一条都不命中，
        // 于是用户看到「共 0 条」而其实搜到了一堆 —— 那比"筛选没延续"糟得多。
        // （排序键保留：那是用户的偏好，不是某次搜索的属性。）
        st.app.category = None;
        st.query = query.clone();
        st.accent = accent.clone();
        // 换一个新模型：整块重建一次是安全的（此时列表本来就是空的）
        st.rows_model = Rc::new(VecModel::from(Vec::new()));
        st.status = format!("搜索中…（第 {page} 页 · {} 家）", targets.len());
        // 发号 —— 这一轮的所有回报都要对得上它
        st.search_gen += 1;
        let gen = st.search_gen;

        ui.set_rows(ModelRc::from(st.rows_model.clone()));
        sync_small(ui, &st);
        gen
    });

    let q = query.clone();
    // ③ `picked` 是 String，异步块要自己持有一份（不能借用 STATE）
    let picked_async = picked.clone();
    spawn(async move {
        // ⚠️ #4 之后 `providers` 是**本地拥有**的一份（由 `provider_set()` 现造），
        // 跟着 `async move` 一起进来 —— 不再是"靠 'static 借"。`http()` 仍是 'static。
        // 真需要 move 的：query / 筛选项 / **provider 集合** / Weak 句柄（都是 Send）。
        let outcome = aggregate::search_stream(
            http(),
            &providers,
            &q,
            SearchArgs {
                providers: picked_async.as_deref(),
                page,
                browse: false,
            },
            |report| {
                let weak = weak.clone();
                let q = q.clone();
                let accent = accent.clone();
                // ⚠️ 关键一跳：数据回 UI 线程。**不能**在这儿直接碰任何 UI 属性。
                let _ = slint::invoke_from_event_loop(move || {
                    let Some(ui) = weak.upgrade() else { return };
                    STATE.with(|s| {
                        let mut st = s.borrow_mut();
                        // ⚠️ 代数围栏：不是这一轮了 ⇒ 这轮已被取代（用户又搜了一次），
                        // 结果**整个丢掉** —— 否则旧结果会被追加进新列表、并按新关键词高亮。
                        if st.search_gen != my_gen {
                            return;
                        }
                        // 高亮关掉时传空关键词 ⇒ 只做转义，不注入 <font>
                        let markup_q = if st.highlight { q.as_str() } else { "" };
                        st.app.apply_report(&report, &markup_q, &accent);
                        // 增量 push：保住用户的滚动位置。
                        // ⚠️ 这条依赖"模型 == 权威 rows"这个不变式：排序/分类 chip 在
                        // `searching` 时是灰的（见 `.slint`），搜索中没人能把模型重排成
                        // `view()`（那样长度就对不上，`skip` 会推开重复行）。
                        // 合并模式下行数 ≠ 权威 rows 长度（多站合一行），
                        // 增量 push 的前提不成立 ⇒ 整块重建（此时列表本来就在变，滚动无意义）
                        if st.app.merge == MergeMode::Off {
                            for r in st.app.rows.iter().skip(st.rows_model.row_count()) {
                                st.rows_model.push(to_slint_row(r, &st.selected));
                            }
                        } else {
                            rebuild_rows_model(&ui, &mut st);
                        }
                        st.status = st.app.summary(true);
                        sync_small(&ui, &st);
                    });
                });
            },
        )
        .await;

        // 收尾：① `has_more` 决定「下一页」亮不亮（它来自**引擎层**，不是"这页满了"的猜测），
        // 再把 searching 关掉、状态行换成最终统计。
        let _ = slint::invoke_from_event_loop(move || {
            let Some(ui) = weak.upgrade() else { return };
            STATE.with(|s| {
                let mut st = s.borrow_mut();

                // ⚠️ 同一道代数围栏：旧搜索的收尾**不能**写状态行与 `has_more`，
                // 否则它会把新一轮刚点亮的「下一页」和统计数字盖回上一轮的。
                if st.search_gen != my_gen {
                    return;
                }

                // #6 把这一轮**每家**的结果落盘（引擎健康度历史）。
                // ⚠️ 数据不用另接管道：`outcome.providers` 里已经有每家的
                // count / error / ms —— 收尾这一刻是唯一能一次拿全的地方。
                // ⚠️ 写失败**静默** —— 一份统计文件不该影响搜索，也不该弹警告。
                // ⚠️ **但不能占着 UI 线程**：`health::append` 超过 5000 行时会
                // `read_to_string` **整文件**一遍再重写（`trim_if_needed`）。
                // 丢给一个独立线程 —— 结果本来就没人在等，失败也是静默的。
                let batch: Vec<health::Record> = outcome
                    .providers
                    .iter()
                    .map(|(id, ps)| health::Record {
                        id: id.clone(),
                        n: ps.count,
                        ok: ps.error.is_none(),
                        ms: ps.ms,
                    })
                    .collect();
                std::thread::spawn(move || {
                    let _ = health::append(&batch);
                });

                st.app.has_more = outcome.has_more;
                // 耗时：各站是**并行**搜的，取最慢那家的 ms 才是用户真正等的时间
                // （求和会算出十几倍）。
                let slowest = outcome
                    .providers
                    .iter()
                    .map(|(_, ps)| ps.ms)
                    .max()
                    .unwrap_or(0);
                ui.set_stats_elapsed(format!("{slowest} ms").into());
                st.status = st.app.summary(false);
                sync_small(&ui, &st);
            });
        });
    });
}

/// ③ 点一个站点开关。**在 UI 线程调用** —— 只改状态、发一次同步，不触发搜索。
///
/// 不自动重搜是**有意的**：勾选是"下一次搜索的输入"，
/// 每点一下都重搜 17 家会把站点打爆，而且用户往往要连点好几家。
fn toggle_site(ui: &AppWindow, id: String) {
    STATE.with(|s| {
        let mut st = s.borrow_mut();
        let Some(on) = st.app.toggle_site(&id) else {
            return;
        };
        let picked = st.app.sites.iter().filter(|s| s.on).count();
        let total = st.app.sites.len();
        st.status = if picked == total {
            format!("已选全部 {total} 家")
        } else if picked == 0 {
            "一个站点都没勾选 —— 至少勾一家再搜".to_string()
        } else {
            format!(
                "已选 {picked}/{total} 家{}",
                if on { "" } else { "（取消了一家）" }
            )
        };
        sync_small(ui, &st);
    });
}

// ---------------------------------------------------------------------------
// #1 排序 / 分类（UI 层的视图）
// ---------------------------------------------------------------------------

/// #1 点一个排序键。**在 UI 线程调用** —— 同一个键再点一次翻方向。
///
/// ⚠️ 排序会**重编号 `idx`** ⇒ 必须整块重建模型（`rebuild_rows_model`）。
/// ⚠️ 搜索**进行中**新到的行是**追加在末尾**的（不插进已排好的序列）——
/// 所以这两个按钮在 `searching` 时是灰的（见 `.slint`）：排一个还在长的列表没有意义。
fn pick_sort(ui: &AppWindow, id: String) {
    let Some(key) = SortKey::parse(&id) else {
        return;
    };
    // 重排会重编号 idx ⇒ 详情必须收起（否则按钮会把磁力推到别的行上）
    close_detail(ui);
    STATE.with(|s| {
        let mut st = s.borrow_mut();
        let q = st.query.clone();
        st.app.pick_sort(key, &q);
        rebuild_rows_model(ui, &mut st);
        sync_small(ui, &st);
        save_ui_prefs(&st);
    });
}

/// #1 点一个分类 chip（`id` 是空串 = 全部）。**不改 `rows`**，只改视图。
fn pick_category(ui: &AppWindow, id: String) {
    // 视图会换成子集、idx 重新编号 ⇒ 同上，收起详情
    close_detail(ui);
    // 被筛掉的行还留在「勾选」里会让批量操作作用到看不见的行上 ⇒ 换分类就清空
    STATE.with(|s| {
        let mut st = s.borrow_mut();
        if !st.selected.is_empty() {
            st.selected.clear();
            ui.set_selected_count(0);
        }
    });
    STATE.with(|s| {
        let mut st = s.borrow_mut();
        st.app
            .set_category(if id.is_empty() { None } else { Some(id) });
        rebuild_rows_model(ui, &mut st);
        sync_small(ui, &st);
    });
}

// ---------------------------------------------------------------------------
// 视频搜索（在线影视 → 打开网页）
// ---------------------------------------------------------------------------

/// 开始一轮 Video 搜索。**在 UI 线程调用**。
///
/// 3 家**顺序**请求：每家一次网络往返，但只有 3 家，顺序实现更简单；
/// 「慢站不拖累快站」在 24 家的 BT 侧才明显。
fn start_video_search(ui: &AppWindow, query: String) {
    let weak = ui.as_weak();
    close_detail(ui);

    let (gen, q, json_sites) = STATE.with(|s| {
        let mut st = s.borrow_mut();
        st.selected.clear();
        st.video_items.clear();
        st.video_model = Rc::new(VecModel::from(Vec::new()));
        ui.set_selected_count(0);
        ui.set_video_rows(ModelRc::from(st.video_model.clone()));
        ui.set_total(0);
        ui.set_searching(true);
        ui.set_has_more(false);
        // 家数 = 静态站（编译期常量）+ 用户导入的 JSON 源
        let total = video::registry().len() + st.video_sources.len();
        st.status = format!("视频搜索中…（{total} 家）");
        ui.set_status_text(st.status.clone().into());

        // 代数围栏：与 BT 的 search_gen 同一套理由 —— 旧一轮的回报不能写进新列表。
        st.video_gen += 1;
        (st.video_gen, query, st.video_sources.clone())
    });

    spawn(async move {
        let providers = video::registry();
        let mut items = Vec::new();
        let mut errs = Vec::new();
        // #6 健康度：视频源以前完全没记录 —— 站改版后只会静默返回 0 条，
        // 与「这个关键词真没资源」在界面上长得一模一样。这里按 BT 那套口径记一份。
        let mut batch: Vec<health::Record> = Vec::new();

        for p in providers {
            let started = std::time::Instant::now();
            let out = p.search(http(), &q, 1).await;
            let ms = started.elapsed().as_millis() as u64;
            batch.push(health::Record {
                // `video:` 前缀：health.jsonl 与 BT 引擎共用一个文件，不加前缀会撞 id
                id: format!("video:{}", p.id()),
                n: out.results.len(),
                ok: out.error.is_none(),
                ms,
            });
            if let Some(e) = out.error {
                errs.push(format!("{}: {e}", p.name()));
            }
            items.extend(out.results);
        }

        // 用户导入的 JSON 源（TVBox type=1）：一次 HTTP + 一次 JSON 解析。
        for site in &json_sites {
            let started = std::time::Instant::now();
            let out = maccms_json::search_at(http(), site, &q, 1).await;
            let ms = started.elapsed().as_millis() as u64;
            batch.push(health::Record {
                id: format!("video:{}", site.id),
                n: out.results.len(),
                ok: out.error.is_none(),
                ms,
            });
            if let Some(e) = out.error {
                errs.push(format!("{}: {e}", site.name));
            }
            items.extend(out.results);
        }

        // 落盘在后台线程上做（`health::append` 超 5000 行要重写整份文件，别占 UI 线程）。
        if !batch.is_empty() {
            let _ = health::append(&batch);
        }

        // #6：本轮之后谁「**最近连续**空手」—— 那才是「站可能改版了」的信号
        // （单次 0 条很正常，`STALE_AFTER` 次连续才是）。读文件同样放后台。
        let stale_n = health::summarize(&health::read_all())
            .iter()
            .filter(|(id, s)| id.starts_with("video:") && s.tail_empty >= health::STALE_AFTER)
            .count();

        let _ = slint::invoke_from_event_loop(move || {
            let Some(ui) = weak.upgrade() else { return };
            STATE.with(|s| {
                let mut st = s.borrow_mut();
                if st.video_gen != gen || ui.get_mode() != 1 {
                    return;
                }

                st.video_items = items;
                let thumb = st.poster_mode == 0;
                let rows: Vec<VideoRow> = st
                    .video_items
                    .iter()
                    .enumerate()
                    .map(|(i, it)| to_video_row(i, it, thumb))
                    .collect();
                st.video_model = Rc::new(VecModel::from(rows));
                ui.set_video_rows(ModelRc::from(st.video_model.clone()));
                // 缩略图模式：前 30 张排队（后台拉，UI 线程灌）
                if thumb {
                    let plan: Vec<(i32, String)> = st
                        .video_items
                        .iter()
                        .take(30)
                        .enumerate()
                        .filter_map(|(i, it)| it.poster.clone().map(|p| (i as i32, p)))
                        .collect();
                    for (idx, url) in plan {
                        spawn_poster(weak.clone(), gen, url, PosterTarget::Row(idx));
                    }
                }
                ui.set_total(st.video_items.len() as i32);
                ui.set_searching(false);

                // #6 视频源的「存活信号」：连空 N 次的站要单独说出来 ——
                // 否则「静默返回 0 条」和「这个关键词真没资源」在界面上完全一样。
                let stale_note = if stale_n == 0 {
                    String::new()
                } else {
                    format!("，{stale_n} 家疑似改版")
                };

                st.status = if st.video_items.is_empty() {
                    if errs.is_empty() {
                        format!("视频搜索：0 条{stale_note}")
                    } else {
                        format!("视频搜索失败：{}{stale_note}", errs.join("; "))
                    }
                } else if errs.is_empty() {
                    format!("视频搜索：{} 条{stale_note}", st.video_items.len())
                } else {
                    format!(
                        "视频搜索：{} 条（{} 家失败）{stale_note}",
                        st.video_items.len(),
                        errs.len()
                    )
                };
                ui.set_status_text(st.status.clone().into());
            });
        });
    });
}

/// 用系统默认浏览器打开 http(s) 链接。
///
/// ⚠️ 只接受 `http/https`：`file:`、`javascript:`、`magnet:` 都不该走到这里
/// （磁力有自己的推送链路）。Windows 用 `explorer <url>` 走 ShellExecute，
/// release 是 windows 子系统，不会弹控制台。
fn open_url(url: &str) -> bool {
    if !(url.starts_with("https://") || url.starts_with("http://")) {
        return false;
    }

    #[cfg(target_os = "windows")]
    {
        std::process::Command::new("explorer")
            .arg(url)
            .spawn()
            .is_ok()
    }

    #[cfg(not(target_os = "windows"))]
    {
        false
    }
}

// ---------------------------------------------------------------------------
// 网盘搜索（Pan 模式 → PanSou 客户端）
// ---------------------------------------------------------------------------

/// 开始一轮 Pan 搜索。**在 UI 线程调用**。
fn start_pan_search(ui: &AppWindow, query: String) {
    let weak = ui.as_weak();
    close_detail(ui);

    let (gen, q, endpoints) = STATE.with(|s| {
        let mut st = s.borrow_mut();
        st.selected.clear();
        st.pan_items.clear();
        st.pan_model = Rc::new(VecModel::from(Vec::new()));
        ui.set_selected_count(0);
        ui.set_pan_rows(ModelRc::from(st.pan_model.clone()));
        ui.set_total(0);
        ui.set_searching(true);
        ui.set_has_more(false);
        st.status = "网盘搜索中…".to_string();
        ui.set_status_text(st.status.clone().into());

        st.pan_gen += 1;
        (st.pan_gen, query, st.pansou.clone())
    });

    spawn(async move {
        // 一个实例都没配 ⇒ 用默认地址兜底（与老行为一致：开箱能连本机 PanSou）。
        let list: Vec<config_store::StoredPansou> = if endpoints.is_empty() {
            vec![config_store::StoredPansou {
                url: "http://127.0.0.1:8888".to_string(),
                token: String::new(),
            }]
        } else {
            endpoints
        };

        let clients: Vec<pan::PanSouClient> = list
            .iter()
            .map(|e| {
                let token = if e.token.trim().is_empty() {
                    None
                } else {
                    Some(e.token.as_str())
                };
                pan::PanSouClient::new(&e.url, token)
            })
            .collect();

        // 主备：第一个没报错的就用它（"0 条" 也算成功，不再往下试）
        let (tried, out) = pan::search_failover(&clients, http(), &q, 200).await;
        let used = clients.get(tried).map(|c| c.base().to_string());
        let total_instances = clients.len();

        let _ = slint::invoke_from_event_loop(move || {
            let Some(ui) = weak.upgrade() else { return };
            STATE.with(|s| {
                let mut st = s.borrow_mut();
                if st.pan_gen != gen || ui.get_mode() != 2 {
                    return;
                }

                st.pan_items = out.results;
                let rows: Vec<PanRow> = st
                    .pan_items
                    .iter()
                    .enumerate()
                    .map(|(i, it)| to_pan_row(i, it))
                    .collect();
                st.pan_model = Rc::new(VecModel::from(rows));
                ui.set_pan_rows(ModelRc::from(st.pan_model.clone()));
                ui.set_total(st.pan_items.len() as i32);
                ui.set_searching(false);

                // 主备切换要说出来：切到备用实例时用户得知道「主的那台挂了」，
                // 否则会以为结果变少是站点的问题。
                let switched = if total_instances > 1 && tried > 0 {
                    match used.as_deref() {
                        Some(u) => format!("（主实例不可用，已切到 {u}）"),
                        None => String::new(),
                    }
                } else {
                    String::new()
                };

                st.status = match out.error {
                    Some(e) => format!("网盘搜索失败：{e}"),
                    None if st.pan_items.is_empty() => format!("网盘搜索：0 条{switched}"),
                    None => format!("网盘搜索：{} 条{switched}", st.pan_items.len()),
                };
                ui.set_status_text(st.status.clone().into());
            });
        });
    });
}

/// 保存 PanSou 端点：**并进列表**（同址覆盖 token，新址成为主实例）后整体落盘。
fn save_pansou(ui: &AppWindow) {
    let url = ui.get_pansou_url().to_string();
    let token = ui.get_pansou_token().to_string();
    let url = if url.trim().is_empty() {
        "http://127.0.0.1:8888".to_string()
    } else {
        url.trim().to_string()
    };

    let list = STATE.with(|s| config_store::upsert_pansou(&s.borrow().pansou, &url, &token));
    let msg = match config_store::save_pansou_all(&list) {
        Ok(()) => config_store::describe_pansou(&list),
        Err(e) => format!("网盘配置保存失败：{e}"),
    };

    // 主实例可能刚被换掉 —— UI 那两个框跟着回填成主实例的值，避免"填 A 显示 B"
    if let Some(primary) = list.first() {
        ui.set_pansou_url(primary.url.clone().into());
        ui.set_pansou_token(primary.token.clone().into());
    }
    STATE.with(|s| {
        let mut st = s.borrow_mut();
        st.pansou = list;
        st.status = msg.clone();
    });
    ui.set_pansou_status(msg.clone().into());
    ui.set_status_text(msg.into());
}

/// 探活：先 `GET /api/health` 看活不活，活了再把 `plugins[]` 报出来。
///
/// 为什么要报插件：PanSou 的源是**编译期注册的 Go 插件**，本项目搬不过来；
/// 但「这个实例支持哪些源」能直接回答用户最常见的那句「为什么搜不到夸克」。
fn probe_pansou(ui: &AppWindow) {
    let raw = ui.get_pansou_url().to_string();
    let raw = if raw.trim().is_empty() {
        "http://127.0.0.1:8888".to_string()
    } else {
        raw.trim().to_string()
    };
    let Some(url) = downloaders::safe_http_url(&raw) else {
        ui.set_pansou_status("地址不合法：只接受 http:// 或 https://".into());
        return;
    };
    let token = ui.get_pansou_token().to_string();

    ui.set_pansou_status("探测中…".into());

    let weak = ui.as_weak();
    spawn(async move {
        let tok = if token.trim().is_empty() {
            None
        } else {
            Some(token.as_str())
        };
        let client = pan::PanSouClient::new(&url, tok);

        let msg = if !client.health(http()).await {
            format!("连不上：{url}")
        } else {
            match client.plugins(http()).await {
                Some(list) if !list.is_empty() => {
                    let shown: Vec<&str> = list.iter().take(6).map(String::as_str).collect();
                    format!("在线 · {} 个源：{}", list.len(), shown.join("、"))
                }
                _ => format!("在线（没报插件列表）：{url}"),
            }
        };

        let _ = slint::invoke_from_event_loop(move || {
            let Some(ui) = weak.upgrade() else { return };
            ui.set_pansou_status(msg.clone().into());
            STATE.with(|s| s.borrow_mut().status = msg.clone());
            ui.set_status_text(msg.into());
        });
    });
}

/// 打开一条网盘结果：打开链接；有提取码就顺手复制。
fn open_pan(ui: &AppWindow, idx: i32) {
    let item = STATE.with(|s| s.borrow().pan_items.get(idx as usize).cloned());
    let Some(item) = item else { return };

    if !open_url(&item.url) {
        let msg = format!("打不开这个链接：{}", item.url);
        STATE.with(|s| s.borrow_mut().status = msg.clone());
        ui.set_status_text(msg.into());
        return;
    }

    match &item.code {
        Some(code) => copy_text(ui, code, format!("已打开网盘，提取码 {code} 已复制")),
        None => {
            let msg = "已打开网盘链接".to_string();
            STATE.with(|s| s.borrow_mut().status = msg.clone());
            ui.set_status_text(msg.into());
        }
    }
}

/// 「找字幕」：把这一行的片名清洗成查询词，拼某家字幕站的搜索页，交给系统浏览器。
///
/// ⚠️ **不抓字幕列表、不下载** —— L1 只是把「已有能力漏掉的一个维度」补上，
/// 分级理由见 `docs/BACKLOG-ZHUIJU.md` §2.1。站点改版/换域名只改
/// [`bt_providers::subs`] 里的一条表项，不碰这里。
fn find_subtitle(ui: &AppWindow, idx: i32, site_id: &str) {
    let Some(site) = subs::site(site_id) else {
        return;
    };

    let title = STATE.with(|s| s.borrow().app.row(idx).map(|r| r.title_plain.clone()));
    let Some(title) = title else { return };

    // 种子标题直接拿去搜基本搜不到 —— 先抠片名（纯函数，有单测）。
    let query = subs::query_from_title(&title);
    let Some(url) = subs::search_url(site, &query) else {
        let msg = "这一行的标题里抠不出片名，没法搜字幕".to_string();
        STATE.with(|s| s.borrow_mut().status = msg.clone());
        ui.set_status_text(msg.into());
        return;
    };

    let msg = if open_url(&url) {
        format!("已在 {} 搜「{query}」", site.name)
    } else {
        format!("打不开这个链接：{url}")
    };
    STATE.with(|s| s.borrow_mut().status = msg.clone());
    ui.set_status_text(msg.into());
}

// ---------------------------------------------------------------------------
// 数据源导入 / 清空
// ---------------------------------------------------------------------------

/// 导入数据源：抓一次 URL → 猜格式 → 解析成 `SourceEntry` → 并进 `sources.json`。
///
/// 支持四种格式（TVBox 单仓/多仓、LibreTV SourceList v2、Prowlarr 清单、裸 URL 列表），
/// 判据见 `source_import::guess_format`。
///
/// ⚠️ 这是全应用**唯一**会去抓用户随手粘贴的 URL 的地方（下载器探测只打本机）。
/// 所以：只放行 `http(s)`，**不做递归**（多仓只提示子仓地址），也不内置任何配置。
fn import_sources(ui: &AppWindow) {
    let raw = ui.get_tvbox_url().to_string();
    let Some(url) = downloaders::safe_http_url(&raw) else {
        ui.set_tvbox_status("地址不合法：只接受 http:// 或 https://".into());
        return;
    };

    ui.set_tvbox_status("导入中…".into());
    ui.set_status_text("正在下载数据源配置…".into());

    let weak = ui.as_weak();
    spawn(async move {
        let resp = http().get_text(&url, None).await;
        let parsed: Result<source_import::Imported, String> = match (resp.error, resp.html) {
            (Some(e), _) => Err(format!("下载失败：{e}")),
            (None, Some(body)) if !body.is_empty() => {
                let fmt = source_import::guess_format(&body);
                source_import::import(&body, fmt)
            }
            _ => Err("下载失败：空响应".to_string()),
        };
        let notes = parsed.as_ref().map(|i| i.notes.clone()).unwrap_or_default();

        let _ = slint::invoke_from_event_loop(move || {
            let Some(ui) = weak.upgrade() else { return };

            let (msg, status_msg) = match parsed {
                Ok(imp) => {
                    let mut file = STATE.with(|s| s.borrow().sources.clone());
                    let added = source_import::apply(&mut file, &imp);
                    match sources::save(&file) {
                        Ok(()) => {
                            apply_sources_state(&ui, file);
                            let note = if notes.is_empty() {
                                String::new()
                            } else {
                                format!("（{}）", notes.join("；"))
                            };
                            let skipped = if imp.skipped > 0 {
                                format!("，跳过 {} 条不支持的", imp.skipped)
                            } else {
                                String::new()
                            };
                            // `added` 对目录类条目是「更新」—— 文案别只说新增，否则用户
                            // 换个目录地址后看到「没有新增源」会以为没生效
                            let msg = if added == 0 {
                                format!("没有新增或更新的源{skipped}{note}")
                            } else {
                                format!("已导入 / 更新 {added} 个源{skipped}{note}")
                            };
                            (msg.clone(), msg)
                        }
                        // 存不下来就别改内存状态 —— 否则重启就"消失"，用户以为丢了
                        Err(e) => (format!("导入失败：{e}"), format!("数据源导入失败：{e}")),
                    }
                }
                Err(e) => {
                    let m = import_error_text(e);
                    (m.clone(), format!("数据源导入失败：{m}"))
                }
            };

            ui.set_tvbox_status(msg.into());
            STATE.with(|s| s.borrow_mut().status = status_msg.clone());
            ui.set_status_text(status_msg.into());
        });
    });
}

/// 把导入器 / 规则引擎的机器码翻成人话（那些码是给测试用的，不该出现在 UI 上）。
fn import_error_text(e: String) -> String {
    match e.as_str() {
        "no_sites_or_urls" => "没解析到 sites / urls —— 这不像一份 TVBox 配置".to_string(),
        "no_sources" => "没解析到 sources —— 这不像一份 LibreTV 源列表".to_string(),
        "no_public_indexers" => "没有可用的公共索引器（只取 type=public）".to_string(),
        "empty_import" => "这份配置里没有能用的源".to_string(),
        // —— 规则相关的码（批次 3b）——
        "rule_empty" => "规则为空".to_string(),
        "rule_base_invalid" => "规则里的 base 必须是 http:// 或 https:// 地址".to_string(),
        "rule_no_search" => "规则缺 search 段".to_string(),
        "rule_no_path" => "规则缺 search.path（搜索路径）".to_string(),
        "rule_no_rows" => "规则缺 rows（结果行的选择器）".to_string(),
        "rule_no_fields" => "规则缺 fields（标题/磁力等字段的选择器）".to_string(),
        "rule_unsupported" => "这条规则当前不支持（例如 POST、需要登录）".to_string(),
        _ => {
            if let Some(bad) = e.strip_prefix("unsupported_filter:") {
                format!(
                    "不支持的 filter：{bad}（白名单：{}）",
                    cardigann::SUPPORTED_FILTERS.join(" / ")
                )
            } else if let Some(rest) = e.strip_prefix("bad_json: ") {
                format!("不是合法 JSON：{rest}")
            } else if let Some(rest) = e.strip_prefix("bad_yaml: ") {
                format!("YAML 解析失败：{rest}")
            } else if let Some(rest) = e.strip_prefix("bad_rule: ") {
                format!("规则格式不对：{rest}")
            } else {
                e
            }
        }
    }
}

/// 规则文本（JSON / YAML）→ 可执行的 `Definition`。
fn rule_def_from_text(text: &str) -> Result<cardigann::Definition, String> {
    let imp = source_import::import(text, source_import::Format::Rule)?;
    let rule = imp
        .entries
        .first()
        .and_then(|e| e.rule.clone())
        .ok_or_else(|| "rule_empty".to_string())?;
    cardigann::from_user_rule(&rule)
}

/// 添加订阅（然后立刻刷新一次）。
///
/// 订阅就是一个「返回源清单的 URL」—— 格式按内容自动判断（与导入器同一套判据），
/// 所以用户不用告诉我们是 TVBox 还是 LibreTV。
fn add_subscription(ui: &AppWindow) {
    let raw = ui.get_sub_url().to_string();
    let Some(url) = downloaders::safe_http_url(&raw) else {
        ui.set_sub_status("地址不合法：只接受 http:// 或 https://".into());
        return;
    };
    let name = source_import::host_of(&url).to_string();
    let id = format!("sub:{name}");

    let mut file = STATE.with(|s| s.borrow().sources.clone());
    if file
        .subscriptions
        .iter()
        .any(|s| s.id == id || s.url == url)
    {
        ui.set_sub_status("这个订阅已经在列表里".into());
        return;
    }
    file.subscriptions.push(sources::Subscription {
        id,
        name,
        url,
        // 空 ⇒ 刷新时按内容判断；不预判是因为同一个 URL 后面可能换格式
        format: String::new(),
        enabled: true,
        last_sync: 0,
    });

    if let Err(e) = sources::save(&file) {
        ui.set_sub_status(format!("保存失败：{e}").into());
        return;
    }
    STATE.with(|s| s.borrow_mut().sources = file);
    refresh_subscriptions(ui);
}

/// 刷新所有启用的订阅（启动时也会调一次）。
///
/// **合并规则见 [`sources::merge_refreshed`]**：只换定义，用户关掉的源不会被重新打开，
/// 手改过的规则也不会被订阅覆盖。
fn refresh_subscriptions(ui: &AppWindow) {
    let subs: Vec<sources::Subscription> = STATE.with(|s| {
        s.borrow()
            .sources
            .subscriptions
            .iter()
            .filter(|x| x.enabled)
            .cloned()
            .collect()
    });
    if subs.is_empty() {
        ui.set_sub_status("还没有订阅".into());
        return;
    }
    ui.set_sub_status(format!("刷新 {} 个订阅…", subs.len()).into());

    let weak = ui.as_weak();
    spawn(async move {
        let mut got: Vec<sources::SourceEntry> = Vec::new();
        let mut bad: Vec<String> = Vec::new();

        // 串行拉：订阅通常只有个位数，串行更容易给出「谁失败了」的清晰归因
        for sub in &subs {
            let resp = http().get_text(&sub.url, None).await;
            let body = match (resp.error, resp.html) {
                (Some(e), _) => {
                    bad.push(format!("{}：{e}", sub.name));
                    continue;
                }
                (None, Some(b)) if !b.is_empty() => b,
                _ => {
                    bad.push(format!("{}：空响应", sub.name));
                    continue;
                }
            };
            let fmt = source_import::guess_format(&body);
            match source_import::import(&body, fmt) {
                Ok(imp) => got.extend(imp.entries),
                Err(e) => bad.push(format!("{}：{}", sub.name, import_error_text(e))),
            }
        }

        let _ = slint::invoke_from_event_loop(move || {
            let Some(ui) = weak.upgrade() else { return };

            let mut file = STATE.with(|s| s.borrow().sources.clone());
            let (added, updated) = sources::merge_refreshed(&mut file, &got);

            let ids: Vec<String> = subs.iter().map(|s| s.id.clone()).collect();
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs() as i64)
                .unwrap_or(0);
            for s in file.subscriptions.iter_mut() {
                if ids.contains(&s.id) {
                    s.last_sync = now;
                }
            }

            let msg = match sources::save(&file) {
                Ok(()) => {
                    apply_sources_state(&ui, file);
                    let mut m = format!("订阅刷新：新增 {added}、更新 {updated}");
                    if !bad.is_empty() {
                        m.push_str(&format!("；失败 {} 个：{}", bad.len(), bad.join("；")));
                    }
                    m
                }
                Err(e) => format!("保存失败：{e}"),
            };

            ui.set_sub_status(msg.clone().into());
            STATE.with(|s| s.borrow_mut().status = msg.clone());
            ui.set_status_text(msg.into());
        });
    });
}

/// 原因码 → 人话。未知码给个兜底（宁可含糊，也别把机器码漏给用户）。
fn incompatible_text(code: &str) -> &'static str {
    match code {
        "login" => "需要登录",
        "no_search" => "没有 search 段",
        "no_path" => "没有搜索路径",
        "method_not_get" => "搜索用的是 POST",
        "no_rows" => "没有行选择器",
        "no_fields" => "没有字段定义",
        _ => "结构不支持",
    }
}

/// 拉取目录成员的定义，存到 `%APPDATA%/bt-search/cardigann/`。
///
/// - `force == false`：只拉**已启用且没缓存**的（默认行为）。
/// - `force == true`：已启用的全部重拉（站点改版 / 目录升级后要用）。
///
/// 为什么是手动按钮而不是启动自动拉：80 个站 × 每个一次请求，启动就干这事太贵；
/// 而且用户可能只想开两三个。
///
/// ⚠️ 「成功」的口径是**能搜**，不是**下载成功**：解析失败或结构不支持（要登录 / POST /
/// 没有 rows…）的定义**不落盘**，分别计入 `bad` / `incompatible` 报出来。之前只看
/// `save_definition` 的返回值，于是「成功 6/6」换来零结果 —— 见 `.audit/` 的审查记录。
fn prepare_catalog(ui: &AppWindow, force: bool) {
    // 重入保护：连点两下不能变成两轮 × 串行 80 个请求（目录站是第三方公共服务）
    let busy = STATE.with(|s| {
        let mut st = s.borrow_mut();
        if st.catalog_pulling {
            true
        } else {
            st.catalog_pulling = true;
            false
        }
    });
    if busy {
        ui.set_catalog_status("正在拉取，等这一轮结束".into());
        return;
    }

    // 「重拉全部」= 用户认为之前判死的定义可能已经修好 ⇒ 忘掉那些结论
    if force {
        STATE.with(|s| s.borrow_mut().catalog_incompatible.clear());
    }

    let (need, total, known_bad) = STATE.with(|s| {
        let st = s.borrow();
        let mut need: Vec<(String, String, String)> = Vec::new();
        let mut total = 0usize;
        let mut known_bad = 0usize;

        for e in &st.sources.sources {
            if !e.enabled
                || e.kind != sources::Kind::Bt
                || e.adapter != sources::Adapter::CardigannCatalog
            {
                continue;
            }
            let Some(url) = e.url.as_deref() else {
                continue;
            };
            let ver = sources::catalog_version(url);
            for m in sources::enabled_members(e) {
                total += 1;
                // 本会话已经判定「结构不支持」的不再重复下载（否则每次点按钮都重来一遍）
                if st
                    .catalog_incompatible
                    .contains(&format!("{ver}__{}", m.id))
                {
                    known_bad += 1;
                    continue;
                }
                if force || sources::cached_definition(&ver, &m.id).is_none() {
                    need.push((ver.clone(), m.id.clone(), m.name.clone()));
                }
            }
        }
        (need, total, known_bad)
    });

    let clear_busy = || STATE.with(|s| s.borrow_mut().catalog_pulling = false);

    if total == 0 {
        clear_busy();
        ui.set_catalog_status("没有启用的目录成员（先导入 Prowlarr 清单）".into());
        return;
    }
    if need.is_empty() {
        clear_busy();
        // 缓存没变，但用户可能刚切过成员开关 —— 顺手重建一次（幂等）
        rebuild_rule_providers(&STATE.with(|s| s.borrow().sources.clone()));
        let msg = if known_bad > 0 {
            format!("{total} 个成员都已处理：{known_bad} 个结构不支持、其余已缓存（要重试点「重拉全部」）")
        } else {
            format!("{total} 个成员都已缓存（要重拉点「重拉全部」）")
        };
        ui.set_catalog_status(msg.into());
        return;
    }

    ui.set_catalog_status(format!("拉取 {} 个定义…", need.len()).into());

    let weak = ui.as_weak();
    spawn(async move {
        let mut ok = 0usize;
        let mut bad: Vec<String> = Vec::new();
        // 结构上跑不了的：不落盘、单独报（原因码见 incompatible_text）
        let mut incompatible: Vec<String> = Vec::new();
        // 它们的 `{ver}__{id}` 键 —— 写回 STATE，本会话别再重复下载
        let mut incompatible_keys: Vec<String> = Vec::new();
        // 用了我们没实现的 filter 的成员：不拦（否则中文站几乎全废），但要报出来
        let mut degraded: Vec<String> = Vec::new();

        for (ver, id, name) in &need {
            // 目录站是第三方公共服务：串行 + 每轮间隔，别把它打穿
            tokio::time::sleep(std::time::Duration::from_millis(120)).await;

            // id 来自远程 JSON：拼 URL 之前先过白名单（写盘那条路也用它）
            if !sources::safe_member_id(id) {
                bad.push(format!("{name}：id 不合法，已跳过"));
                continue;
            }
            let url = cardigann::definition_url(ver, id);
            let resp = http().get_text(&url, None).await;
            match (resp.error, resp.html) {
                (None, Some(body)) if !body.trim().is_empty() => {
                    let def = match cardigann::parse_definition(&body) {
                        Ok(d) => d,
                        Err(e) => {
                            bad.push(format!("{name}：定义解析失败（{e}）"));
                            continue;
                        }
                    };
                    if let Some(reason) = cardigann::incompatible_reason(&def) {
                        incompatible.push(format!("{name}（{}）", incompatible_text(reason)));
                        incompatible_keys.push(format!("{ver}__{id}"));
                        continue;
                    }
                    for f in cardigann::unsupported_filters(&def) {
                        if !degraded.contains(&f) {
                            degraded.push(f);
                        }
                    }
                    match sources::save_definition(ver, id, &body) {
                        Ok(()) => ok += 1,
                        Err(_) => bad.push(format!("{name}：写缓存失败")),
                    }
                }
                (Some(e), _) => bad.push(format!("{name}：{e}")),
                _ => bad.push(format!("{name}：空响应")),
            }
        }

        let _ = slint::invoke_from_event_loop(move || {
            let Some(ui) = weak.upgrade() else { return };
            STATE.with(|s| {
                let mut st = s.borrow_mut();
                st.catalog_pulling = false;
                for k in incompatible_keys {
                    st.catalog_incompatible.insert(k);
                }
            });
            // 缓存变了 ⇒ 重建 provider（新拉到的那些要参与搜索）
            rebuild_rule_providers(&STATE.with(|s| s.borrow().sources.clone()));

            let preview = |v: &[String], n: usize| -> String {
                v.iter().take(n).cloned().collect::<Vec<_>>().join("、")
            };
            let mut msg = format!("目录定义：可搜 {ok} / {}", need.len());
            if !incompatible.is_empty() {
                msg.push_str(&format!(
                    "；{} 个结构不支持：{}",
                    incompatible.len(),
                    preview(&incompatible, 4)
                ));
            }
            if !degraded.is_empty() {
                msg.push_str(&format!(
                    "；{} 个 filter 未实现（按原样处理）：{}",
                    degraded.len(),
                    degraded.join("、")
                ));
            }
            if !bad.is_empty() {
                msg.push_str(&format!("；失败 {}：{}", bad.len(), preview(&bad, 3)));
            }
            ui.set_catalog_status(msg.clone().into());
            STATE.with(|s| s.borrow_mut().status = msg.clone());
            ui.set_status_text(msg.into());
        });
    });
}

/// 「测试」：真跑一次搜索，报条数与耗时。
///
/// 为什么要真跑：规则里最多的错不是语法，而是**选择器选不中**（站点结构变了 / 猜错了）。
/// 光校验语法通过、存进去、然后永远 0 条 —— 那种失败最难查。
fn test_rule(ui: &AppWindow) {
    let text = ui.get_rule_text().to_string();
    if text.trim().is_empty() {
        ui.set_rule_status("先贴一条规则".into());
        return;
    }
    let def = match rule_def_from_text(&text) {
        Ok(d) => d,
        Err(e) => {
            ui.set_rule_status(import_error_text(e).into());
            return;
        }
    };

    // 关键词：优先用当前搜索框里的，没有就 "test"（大多数站对任意串都会返回点什么）
    let q = STATE.with(|s| {
        let q = s.borrow().query.clone();
        if q.trim().is_empty() {
            "test".to_string()
        } else {
            q
        }
    });
    ui.set_rule_status("测试中…".into());

    let weak = ui.as_weak();
    spawn(async move {
        let started = std::time::Instant::now();
        let out = cardigann::search_at(http(), &def, "rule:test", &q, 1).await;
        let ms = started.elapsed().as_millis();
        let msg = match out.error {
            Some(e) => format!("测试失败：{e}"),
            None => format!("搜「{q}」拿到 {} 条（{ms} ms）", out.results.len()),
        };

        let _ = slint::invoke_from_event_loop(move || {
            let Some(ui) = weak.upgrade() else { return };
            ui.set_rule_status(msg.clone().into());
            STATE.with(|s| s.borrow_mut().status = msg.clone());
            ui.set_status_text(msg.into());
        });
    });
}

/// 「保存」：走导入器 → 并进 `sources.json` → 重建 provider（下轮搜索即生效）。
fn save_rule(ui: &AppWindow) {
    let text = ui.get_rule_text().to_string();
    if text.trim().is_empty() {
        ui.set_rule_status("先贴一条规则".into());
        return;
    }
    let imp = match source_import::import(&text, source_import::Format::Rule) {
        Ok(i) => i,
        Err(e) => {
            ui.set_rule_status(import_error_text(e).into());
            return;
        }
    };
    let id = imp
        .entries
        .first()
        .map(|e| e.id.clone())
        .unwrap_or_default();

    let mut file = STATE.with(|s| s.borrow().sources.clone());
    let added = source_import::apply(&mut file, &imp);
    let msg = match sources::save(&file) {
        Ok(()) => {
            apply_sources_state(ui, file);
            if added == 0 {
                format!("这条规则已经在列表里：{id}（内容已更新）")
            } else {
                format!("已保存规则 {id}，下轮搜索生效")
            }
        }
        Err(e) => format!("保存失败：{e}"),
    };

    ui.set_rule_status(msg.clone().into());
    STATE.with(|s| s.borrow_mut().status = msg.clone());
    ui.set_status_text(msg.into());
}

/// 清掉所有**导入的** JSON 影视源（内置项与订阅不动）。
fn clear_tvbox(ui: &AppWindow) {
    let mut file = STATE.with(|s| s.borrow().sources.clone());
    let before = file.sources.len();
    file.sources
        .retain(|s| s.builtin || s.adapter != sources::Adapter::MaccmsJson);
    let removed = before - file.sources.len();

    let msg = match sources::save(&file) {
        Ok(()) => format!("已移除 {removed} 个导入的影视源"),
        Err(e) => format!("清空失败：{e}"),
    };
    apply_sources_state(ui, file);
    ui.set_tvbox_status(msg.clone().into());
    STATE.with(|s| s.borrow_mut().status = msg.clone());
    ui.set_status_text(msg.into());
}

/// 把「注册表变了」同步到 UI 与内存：视频源视图、家数、摘要行。
fn apply_sources_state(ui: &AppWindow, file: sources::SourcesFile) {
    let sites = sources::video_json_sites(&file);
    ui.set_video_sites((video::registry().len() + sites.len()) as i32);
    ui.set_sources_status(sources::describe(&file).into());
    refresh_member_rows(ui, &file);
    STATE.with(|s| {
        let mut st = s.borrow_mut();
        st.video_sources = sites;
        st.sources = file;
    });
    // 规则是 BT 侧的 provider —— 注册表变了要重建工厂，否则新加的规则不会参与搜索
    rebuild_rule_providers(&STATE.with(|s| s.borrow().sources.clone()));
}

// ---------------------------------------------------------------------------
// 推送（磁力 → 下载器）
// ---------------------------------------------------------------------------

/// 点一行的按钮。**在 UI 线程调用**。
///
/// 一次点击走完整条链：没有磁力就**先惰性解析**，再推给下载器
/// （对那 6 家 `needs_magnet` 的站点，用户不需要点两次）。
fn push_row(ui: &AppWindow, idx: i32) {
    // 先把要用的东西抄出来，别把 borrow 带进异步
    let plan = STATE.with(|s| {
        let mut st = s.borrow_mut();
        let Some(row) = st.app.row(idx).cloned() else {
            return None;
        };
        let Some((kind, cfg)) = st.downloader.clone() else {
            st.status = "还没配置下载器：填地址 → 保存（或先「探测」）".to_string();
            sync_small(ui, &st);
            return None;
        };

        match row.magnet() {
            Some(m) => Some(Plan {
                key: row.key,
                kind,
                cfg,
                provider: row.provider.clone(),
                detail_url: row.detail_url.clone(),
                magnet: m.to_string(),
                need_resolve: false,
            }),
            None => {
                let Some(url) = row.detail_url.clone() else {
                    st.status = "这条既没有磁力也没有详情页，拿不到".to_string();
                    sync_small(ui, &st);
                    return None;
                };
                Some(Plan {
                    key: row.key,
                    kind,
                    cfg,
                    provider: row.provider.clone(),
                    detail_url: Some(url),
                    magnet: String::new(),
                    need_resolve: true,
                })
            }
        }
    });

    let Some(plan) = plan else { return };

    // 立刻反馈：按钮变成「解析中…」/「已推送 ✓」由异步阶段写
    STATE.with(|s| {
        let mut st = s.borrow_mut();
        st.app.set_action_by_key(
            plan.key,
            if plan.need_resolve {
                ui_model::RowAction::Resolving
            } else {
                ui_model::RowAction::Done
            },
        );
        st.status = if plan.need_resolve {
            format!("正在解析磁力（{}）…", plan.provider)
        } else {
            format!("正在推送到 {}…", plan.kind.as_str())
        };
        sync_small(ui, &st);
        refresh_row(&st, plan.key);
        refresh_detail(ui, &st);
    });

    let weak = ui.as_weak();
    // ⚠️ **必须在 `spawn` 之前取**：`provider_set()` 读的是 `thread_local` 的 `INJECTED`
    // （#4），而 tokio 的后台线程是**另一个线程** —— 在那里调会读到 `None`，
    // 于是退回静态注册表、`--selftest` 的假 provider 就找不到了。
    // 旧代码用 `registry()`（`'static`）从哪个线程读都对，这是本次改动**引入的新风险**。
    let resolve_providers = provider_set();
    spawn(async move {
        let key = plan.key;

        // 第 1 步：需要就先惰性解析磁力
        let magnet = if plan.need_resolve {
            let url = plan.detail_url.clone().unwrap_or_default();
            // `Box<dyn Provider>` **不是 Clone**，所以这里只能借（集合已经 move 进来了）。
            let Some(p) = resolve_providers.iter().find(|p| p.id() == plan.provider) else {
                finish(&weak, key, format!("找不到站点 {}", plan.provider));
                return;
            };

            // ⚠️ 只调**一次**。解析是网络请求，调两次就是两次请求
            //（而且第二次可能拿到不同的结果）。
            let out = p.resolve_magnet(http(), &url).await;
            match out.magnet.filter(|m| !m.is_empty()) {
                Some(m) => m,
                // 拿不到磁力：优先用 provider 给的错误串；没有就用 JS 的兜底文案
                // （`/api/magnet` 在找不到 resolver 时回的就是 `no resolver`）。
                None => {
                    finish(
                        &weak,
                        key,
                        out.error.unwrap_or_else(|| "no resolver".to_string()),
                    );
                    return;
                }
            }
        } else {
            plan.magnet.clone()
        };

        // 第 2 步：推送
        let pushed = downloaders::push(plan.kind, &plan.cfg, &magnet).await;
        let _ = slint::invoke_from_event_loop(move || {
            let Some(ui) = weak.upgrade() else { return };
            STATE.with(|s| {
                let mut st = s.borrow_mut();
                match pushed {
                    Ok(out) => {
                        st.app.set_magnet_by_key(key, magnet);
                        st.app.set_action_by_key(key, ui_model::RowAction::Done);
                        st.status =
                            format!("已推送到 {}（HTTP {}）", plan.kind.as_str(), out.status);
                    }
                    Err(e) => {
                        st.app.set_action_by_key(key, ui_model::RowAction::Ready);
                        st.status = format!("推送失败：{e}");
                    }
                }
                sync_small(&ui, &st);
                refresh_row(&st, key);
                refresh_detail(&ui, &st);
            });
        });
    });
}

struct Plan {
    /// **稳定 key**（不是下标）—— 这个计划要跨越一次网络往返，
    /// 期间用户可能点排序 chip 而把 `idx` 重编号（见 `RowData::key`）。
    key: u64,
    kind: Kind,
    cfg: Config,
    provider: String,
    detail_url: Option<String>,
    magnet: String,
    need_resolve: bool,
}

/// 把某个失败原因写回界面（由后台线程调用）。
fn finish(weak: &slint::Weak<AppWindow>, key: u64, msg: String) {
    let weak = weak.clone();
    let _ = slint::invoke_from_event_loop(move || {
        let Some(ui) = weak.upgrade() else { return };
        STATE.with(|s| {
            let mut st = s.borrow_mut();
            st.app.set_action_by_key(key, ui_model::RowAction::Ready);
            st.status = format!("取磁力失败：{msg}");
            sync_small(&ui, &st);
            refresh_row(&st, key);
            refresh_detail(&ui, &st);
        });
    });
}

/// 只刷新一行（按钮文案会变）—— 不必重建整个列表（那会把滚动位置顶回去）。
///
/// ⚠️ 收的是**稳定 key**，不是下标 —— 模型里装的是 [`AppState::view`]（筛选后的子集），
/// 而下标是"权威 `rows` 里的位置"，筛选状态下两者不同 ⇒ 用下标会把**别的行**的内容
/// 画到这张卡上。行已经不在视图里（被筛掉 / 被新搜索清掉）就什么也不做。
fn refresh_row(st: &UiState, key: u64) {
    // ⚠️ 模型里装的是**合并视图**（一行可能代表一组）⇒ 要按"组里是否含这个 key"定位，
    // 不能按 rows 下标。off 模式下 view_rows 一行一组，位置与老的 view() 完全一致。
    let Some((pos, v, expanded)) =
        model_pos(st, |v| v.sources.iter().any(|i| st.app.rows[*i].key == key))
    else {
        return;
    };
    st.rows_model
        .set_row_data(pos, to_slint_row_v(&v, st, expanded));
}

// ---------------------------------------------------------------------------
// 批量选择（勾选 → 批量推送 / 导出 CSV）
// ---------------------------------------------------------------------------

/// 当前**视图里**被勾选的条数（被分类筛掉的旧勾选不算 —— 否则「已选 N 项」会
/// 和屏幕上能看见的勾对不上）。
fn visible_selected(st: &UiState) -> usize {
    let view = st.app.view();
    view.iter().filter(|r| st.selected.contains(&r.key)).count()
}

/// 勾选 / 取消一行。**按 key 存**（排序会重编号 idx），模型里就地更新一行，
/// 不整块重建 —— 重建会把滚动位置顶回去。
fn toggle_row(ui: &AppWindow, idx: i32) {
    STATE.with(|s| {
        let mut st = s.borrow_mut();
        let Some(key) = st.app.row(idx).map(|r| r.key) else {
            return;
        };
        if st.selected.contains(&key) {
            st.selected.remove(&key);
        } else {
            st.selected.insert(key);
        }
        // 同 refresh_row：模型是展平后的合并视图，位置要按组算（含展开的子行）
        if let Some((pos, v, expanded)) = model_pos(&st, |v| st.app.rows[v.leader].idx == idx) {
            st.rows_model
                .set_row_data(pos, to_slint_row_v(&v, &st, expanded));
        }
        let n = visible_selected(&st) as i32;
        ui.set_selected_count(n);
    });
}

/// 全选当前视图。
fn select_all(ui: &AppWindow) {
    STATE.with(|s| {
        let mut st = s.borrow_mut();
        let keys: Vec<u64> = st.app.view().iter().map(|r| r.key).collect();
        if keys.is_empty() {
            return;
        }
        st.selected.extend(keys);
        rebuild_rows_model(ui, &mut st);
        let n = visible_selected(&st) as i32;
        ui.set_selected_count(n);
    });
}

/// 清空勾选。
fn clear_selection(ui: &AppWindow) {
    STATE.with(|s| {
        let mut st = s.borrow_mut();
        if st.selected.is_empty() {
            return;
        }
        st.selected.clear();
        rebuild_rows_model(ui, &mut st);
        ui.set_selected_count(0);
    });
}

/// 批量推送：逐条走 [`push_row`]（没有磁力的仍然先惰性解析）。
///
/// ⚠️ 顺序执行、**不并发**：每条的解析/推送仍由 `push_row` 内部 `spawn` 到运行时，
/// 但这里不额外并发，避免同一批把下载器打满。
fn batch_push(ui: &AppWindow) {
    let idxs: Vec<i32> = STATE.with(|s| {
        let st = s.borrow();
        st.app
            .view()
            .iter()
            .filter(|r| st.selected.contains(&r.key))
            .map(|r| r.idx)
            .collect()
    });
    if idxs.is_empty() {
        STATE.with(|s| {
            let mut st = s.borrow_mut();
            st.status = "先勾选要推送的结果".to_string();
            sync_small(ui, &st);
        });
        return;
    }
    for idx in idxs {
        push_row(ui, idx);
    }
}

/// 一个 CSV 单元格：转义引号、整体加引号，并防 Excel/WPS 公式注入
/// （`=` `+` `-` `@` 开头先加一个单引号 —— 与 Node 版同口径）。
fn csv_cell(s: &str) -> String {
    let guarded =
        if s.starts_with('=') || s.starts_with('+') || s.starts_with('-') || s.starts_with('@') {
            format!("'{s}")
        } else {
            s.to_string()
        };
    format!("\"{}\"", guarded.replace('"', "\"\""))
}

/// 导出勾选结果为 CSV（带 UTF-8 BOM，Excel 直接认中文）。
///
/// ⚠️ 没有文件对话框（没引新依赖）：固定写到数据目录 `selection.csv`，
/// 路径会显示在状态栏里。要"另存为"再谈，别为它加一个 GUI 依赖。
fn export_csv(ui: &AppWindow) {
    let rows: Vec<RowData> = STATE.with(|s| {
        let st = s.borrow();
        st.app
            .view()
            .iter()
            .filter(|r| st.selected.contains(&r.key))
            .map(|r| (*r).clone())
            .collect()
    });
    if rows.is_empty() {
        STATE.with(|s| {
            let mut st = s.borrow_mut();
            st.status = "先勾选要导出的结果".to_string();
            sync_small(ui, &st);
        });
        return;
    }

    let mut out = String::from("标题,来源,做种,大小(字节),infoHash,磁力\r\n");
    for r in &rows {
        let cells = [
            r.title_plain.clone(),
            r.provider.clone(),
            r.seeds.to_string(),
            r.size.map(|v| v.to_string()).unwrap_or_default(),
            r.info_hash.clone().unwrap_or_default(),
            r.magnet.clone().unwrap_or_default(),
        ];
        let line: Vec<String> = cells.iter().map(|c| csv_cell(c)).collect();
        out.push_str(&line.join(","));
        out.push_str("\r\n");
    }

    let Some(dir) = config_store::data_dir() else {
        STATE.with(|s| {
            let mut st = s.borrow_mut();
            st.status = "取不到 %APPDATA%，没导出".to_string();
            sync_small(ui, &st);
        });
        return;
    };
    let path = dir.join("selection.csv");
    let result =
        std::fs::create_dir_all(&dir).and_then(|()| config_store::write_atomic(&path, &out));
    STATE.with(|s| {
        let mut st = s.borrow_mut();
        st.status = match result {
            Ok(()) => format!("已导出 {} 条 → {}", rows.len(), path.display()),
            Err(e) => format!("导出失败：{e}"),
        };
        sync_small(ui, &st);
    });
}

/// 写一行状态（避免每处都重复 borrow + sync）。
fn set_status(ui: &AppWindow, msg: String) {
    STATE.with(|s| {
        let mut st = s.borrow_mut();
        st.status = msg;
        sync_small(ui, &st);
    });
}

/// 复制文本到剪贴板。
///
/// `arboard` 已经是 Slint winit 后端的传递依赖（见 Cargo.toml 注释），
/// 这里直接声明同一个包 —— 不新增下载，也不引第三方进程。
fn copy_text(ui: &AppWindow, text: &str, ok_msg: String) {
    let (msg, ok) = match arboard::Clipboard::new().and_then(|mut c| c.set_text(text.to_string())) {
        Ok(()) => (ok_msg, true),
        Err(e) => (format!("复制失败：{e}"), false),
    };
    if ok {
        flash_toast(ui, &msg);
    }
    set_status(ui, msg);
}

/// 复制成功后的轻提示（toast）：设文案 → 显示 → 1.6 秒后自动隐藏。
///
/// ⚠️ 隐藏必须回到**事件循环线程**上改属性（Slint 的 UI 是单线程的），
/// 所以走 `invoke_from_event_loop`，不能在 tokio 任务里直接 set。
fn flash_toast(ui: &AppWindow, text: &str) {
    ui.set_toast_text(text.into());
    ui.set_toast_shown(true);
    let weak = ui.as_weak();
    spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(1600)).await;
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(ui) = weak.upgrade() {
                ui.set_toast_shown(false);
            }
        });
    });
}

/// 复制一条的磁力。没有磁力（那 6 家要惰性解析）就说清楚下一步怎么做。
fn copy_magnet(ui: &AppWindow, idx: i32) {
    let found = STATE.with(|s| {
        let st = s.borrow();
        st.app.row(idx).map(|r| r.magnet.clone())
    });
    match found {
        Some(Some(m)) if !m.is_empty() => copy_text(ui, &m, "已复制磁力".to_string()),
        Some(_) => set_status(
            ui,
            "这条还没有磁力：先点一次推送（会惰性解析），解析完再复制".to_string(),
        ),
        None => {}
    }
}

/// 批量复制勾选行的磁力（一行一条，跳过没有磁力的）。
fn copy_selected_magnets(ui: &AppWindow) {
    let (magnets, missing) = STATE.with(|s| {
        let st = s.borrow();
        let sel: Vec<&RowData> = st
            .app
            .view()
            .iter()
            .filter(|r| st.selected.contains(&r.key))
            .map(|r| *r)
            .collect();
        let magnets: Vec<String> = sel
            .iter()
            .filter_map(|r| r.magnet.clone())
            .filter(|m| !m.is_empty())
            .collect();
        let missing = sel.len() - magnets.len();
        (magnets, missing)
    });
    if magnets.is_empty() {
        set_status(
            ui,
            "没有可复制的磁力（没勾选，或选中的都还没解析）".to_string(),
        );
        return;
    }
    let suffix = if missing > 0 {
        format!("（{missing} 条无磁力已跳过）")
    } else {
        String::new()
    };
    let msg = format!("已复制 {} 条磁力{}", magnets.len(), suffix);
    copy_text(ui, &magnets.join("\n"), msg);
}

/// 详情面板跟着行一起刷新。
///
/// ⚠️ 收 `&UiState` 而不是自己 `STATE.with` —— 调用点已经在 `borrow_mut()` 里了，
/// 再进一次会 **RefCell 双重借用 panic**。
fn refresh_detail(ui: &AppWindow, st: &UiState) {
    if !ui.get_detail_open() {
        return;
    }
    let idx = ui.get_detail_idx();
    match st.app.row(idx) {
        Some(r) => show_detail(ui, r),
        None => close_detail(ui),
    }
}

// ---------------------------------------------------------------------------
// 下载器配置
// ---------------------------------------------------------------------------

fn save_downloader(ui: &AppWindow) {
    let url = ui.get_downloader_url().to_string();
    if url.trim().is_empty() {
        STATE.with(|s| {
            let mut st = s.borrow_mut();
            st.status = "请先填下载器地址".to_string();
            sync_small(ui, &st);
        });
        return;
    }

    // ⚠️ 信任边界：只放行 http/https。JS 把这一步放在 server.js 的 safeHttpUrl；
    // Rust 侧没有那层服务器，所以放库里 —— 而且 `push` 内部还会再查一次。
    // ⚠️ 这个函数**返回归一化后的 URL**，别只拿它当"合法吗"的谓词：
    // 手输的串可能带空格/大写，归一化结果才是下游该用的那份。
    let Some(url) = downloaders::safe_http_url(&url) else {
        STATE.with(|s| {
            let mut st = s.borrow_mut();
            st.status = "地址不合法：只接受 http:// 或 https://".to_string();
            sync_small(ui, &st);
        });
        return;
    };

    // ⚠️ 认不出来**不能默认成 qBittorrent**：那会把用户填的凭据发到这台主机的
    // qB 登录端点，并把报错误导成"qB 登录失败"。认不出就拒绝保存。
    let Some(kind) = Kind::parse(&ui.get_downloader_kind()) else {
        STATE.with(|s| {
            let mut st = s.borrow_mut();
            st.status = "无法识别的下载器类型（界面状态异常）—— 请重开设置面板再试".to_string();
            sync_small(ui, &st);
        });
        return;
    };
    let secret = ui.get_downloader_secret().to_string();
    let (user, pass, token) = if downloaders::meta_of(kind).auth == downloaders::Auth::Token {
        (String::new(), String::new(), secret)
    } else {
        (ui.get_downloader_user().to_string(), secret, String::new())
    };

    let cfg = Config {
        url,
        user,
        pass,
        token,
    };
    // ② 落盘。⚠️ **失败不致命**：配置在本次会话里照常可用，只是下次要重填 ——
    // 所以把原因塞进状态栏，而不是弹窗 / 退出。
    let saved = match config_store::save(kind, &cfg) {
        Ok(()) => String::new(),
        Err(e) => format!("（{e}）"),
    };
    STATE.with(|s| {
        let mut st = s.borrow_mut();
        st.downloader = Some((kind, cfg));
        st.status = format!("下载器已保存：{}{saved}", kind.as_str());
        sync_small(ui, &st);
    });
}

/// ⑤ 索引器变了 ⇒ 三件事一起做：重建动态工厂、落盘、更新状态栏。
///
/// ⚠️ 三件事**必须一起做**，否则会出现"界面说配了、实际搜不到"（工厂没重建）
/// 或"这次能用、重启就没了"（没落盘）这类难查的错位。
fn apply_indexers(ui: &AppWindow, list: Vec<bt_torznab::IndexerConfig>) {
    rebuild_dynamic_factories(&list);

    // ⚠️ 落盘失败**不致命**：本次会话照常能用（工厂已经重建），只是重启要重填 ——
    // 所以把原因塞进状态栏，而不是弹窗 / 退出（与下载器同口径）。
    let note = match config_store::save_indexers(&list) {
        Ok(()) => String::new(),
        Err(e) => format!("（{e}）"),
    };
    ui.set_indexer_status(format!("{}{note}", config_store::describe(&list)).into());

    // 已配清单也要跟上 —— 加/清空/停用都走这里，所以**只在这一处同步**，
    // 不会出现"状态改了、界面没改"的错位。
    sync_indexers(ui, &list);

    // 加完就把输入框清掉 —— 留着容易让人以为"还没加进去"
    ui.set_indexer_name("".into());
    ui.set_indexer_url("".into());
    ui.set_indexer_key("".into());

    STATE.with(|s| s.borrow_mut().indexers = list);
}

/// 索引器清单 → Slint 模型（每行一个「停用 / 启用」）。
///
/// ⚠️ 文案（含 ✓/✗ 与"停用"/"启用"）**在这里算好** —— `.slint` 里不写条件表达式
/// （那条约定见 `app.slint` 里 `Chip` 的注释，是从一次语法风险里学来的）。
fn sync_indexers(ui: &AppWindow, list: &[bt_torznab::IndexerConfig]) {
    let rows: Vec<IndexerRow> = list
        .iter()
        .map(|c| {
            let name = if c.name.is_empty() {
                c.url.as_str()
            } else {
                c.name.as_str()
            };
            IndexerRow {
                // 身份 = URL（读配置时没 URL 的条目就被丢了 ⇒ 必然非空）。
                // 不用下标：`for ix[i] in …` 那种带索引的写法本项目还没用过，
                // 而"只能靠 CI 验证"的语法不该在没编译器时当首例。
                id: c.url.clone().into(),
                label: format!("{} {name}", if c.enabled { "✓" } else { "✗" }).into(),
                action: if c.enabled { "停用" } else { "启用" }.into(),
            }
        })
        .collect();
    ui.set_indexers(ModelRc::from(Rc::new(VecModel::from(rows))));
}

/// 停用 / 启用某个索引器（按 URL 认身份）。
///
/// ⚠️ 找不到就返回：界面与状态不同步时（例如刚点完「清空」又点到旧的按钮）
/// 宁可什么都不做 —— 不能 panic，也不能改错一行。
fn toggle_indexer(ui: &AppWindow, id: &str) {
    let mut list = STATE.with(|s| s.borrow().indexers.clone());
    let Some(i) = list.iter().position(|c| c.url == id) else {
        return;
    };
    list[i].enabled = !list[i].enabled;
    apply_indexers(ui, list);
}

/// 加一个索引器（同名**覆盖** —— 改完 key 再点一次是常见动作，不该变成两条）。
fn add_indexer(ui: &AppWindow) {
    let name = ui.get_indexer_name().to_string();
    let url = ui.get_indexer_url().to_string();
    let key = ui.get_indexer_key().to_string();

    // ⑤ 用户多半是直接粘贴 Jackett/Prowlarr 的整条 "Copy Torznab Feed" 链接，
    // 那条链接**带着** `?apikey=…` —— 而 `normalize_api_url` 会刻意丢掉整个 query
    // （忠实复刻 JS），所以只能在**这一层**把 key 抠出来省用户一步。
    // ⚠️ 在原始串上抠（下面 `url` 会被归一化结果覆盖）。
    // ⚠️ key 框非空时以用户填的为准 —— 那是显式输入，优先级更高。
    let key_from_url = bt_torznab::extract_api_key(&url);

    if url.trim().is_empty() {
        ui.set_indexer_status("请先填 Torznab 地址".into());
        return;
    }
    // 与下载器同一个信任边界：只放行 http/https（不合法就别存进配置文件了），
    // 并且**把归一化结果留下来**（别丢掉返回值、把未校验的原文存进去）。
    let Some(url) = downloaders::safe_http_url(&url) else {
        ui.set_indexer_status("地址不合法：只接受 http:// 或 https://".into());
        return;
    };

    let name = if name.trim().is_empty() {
        // 名字留空 ⇒ 用地址当代名（比让所有索引器都叫 "Torznab" 有用）
        url.trim().to_string()
    } else {
        name.trim().to_string()
    };
    let api_key = if key.trim().is_empty() {
        key_from_url.unwrap_or_default()
    } else {
        key.trim().to_string()
    };
    let cfg = bt_torznab::IndexerConfig {
        // 空 id ⇒ `TorznabProvider::new` 兜底成 `torznab:<name>`
        id: String::new(),
        name: name.clone(),
        url: url.trim().to_string(),
        api_key,
        enabled: true,
    };

    let mut list = STATE.with(|s| s.borrow().indexers.clone());
    match list.iter().position(|c| c.name == name) {
        Some(i) => list[i] = cfg,
        None => list.push(cfg),
    }
    apply_indexers(ui, list);
}

/// 清空索引器（含文件）。
///
/// ⚠️ 没有"单项删除"：那要给每行一个 Button + 一个行模型；而"同名再添加一次即覆盖"
/// 已经够管理了。真要单个删，改一次 `list.retain(..)` 即可 —— 这里不做是因为
/// 每多一个控件就多一份"只能靠 CI 验证"的风险（见文件头那条 Slint 教训）。
fn clear_indexers(ui: &AppWindow) {
    apply_indexers(ui, Vec::new());
}

fn detect_downloader(ui: &AppWindow) {
    let weak = ui.as_weak();
    STATE.with(|s| {
        let mut st = s.borrow_mut();
        st.status = "正在探测本机下载器…".to_string();
        sync_small(ui, &st);
    });

    spawn(async move {
        let hit = downloaders::detect().await;
        let _ = slint::invoke_from_event_loop(move || {
            let Some(ui) = weak.upgrade() else { return };
            STATE.with(|s| {
                let mut st = s.borrow_mut();
                match hit {
                    Some(d) => {
                        ui.set_downloader_kind(d.kind.as_str().into());
                        ui.set_downloader_url(d.config.url.clone().into());
                        ui.set_downloader_user(d.config.user.clone().into());
                        let secret = if d.config.token.is_empty() {
                            d.config.pass.clone()
                        } else {
                            d.config.token.clone()
                        };
                        ui.set_downloader_secret(secret.into());
                        ui.set_downloader_status(format!("已探测到 {}", d.kind.as_str()).into());
                        st.status = format!("探测到下载器：{}", d.kind.as_str());
                        st.downloader = Some((d.kind, d.config));
                    }
                    None => {
                        ui.set_downloader_status("没探测到（试试手填地址）".into());
                        st.status = "没探测到本机下载器".to_string();
                    }
                }
                sync_small(&ui, &st);
            });
        });
    });
}

// ---------------------------------------------------------------------------
// 入口
// ---------------------------------------------------------------------------

/// 把窗口的初始状态与**全部回调**接上。
///
/// ⚠️ 抽成函数是**必须的**，不是整洁癖：`--selftest` 必须走**同一条**接线，
/// 否则它验的就不是真程序（测了个平行的实现，等于没测）。
fn wire(ui: &AppWindow) {
    // 让 .slint 的初始模型指向 thread-local 里那个（空的）模型 ——
    // 否则 `rows` 是另一个空模型，后面 push 的行不会显示出来。
    STATE.with(|s| {
        let st = s.borrow();
        ui.set_rows(ModelRc::from(st.rows_model.clone()));
        ui.set_video_rows(ModelRc::from(st.video_model.clone()));
        ui.set_pan_rows(ModelRc::from(st.pan_model.clone()));
    });
    // ⚠️ 影视源的家数在下面加载完 `videosources.json` 之后统一 set（含导入的源），
    // 这里不再单独设一次 —— 设两次只会让先设的那个成为误导。

    // PanSou 配置（方案 A：外部服务；多实例，第一个是主）。
    let pansou_list = config_store::load_pansou_all();
    let (pansou_url, pansou_token) = match pansou_list.first() {
        Some(p) => (p.url.clone(), p.token.clone()),
        None => ("http://127.0.0.1:8888".to_string(), String::new()),
    };
    ui.set_pansou_status(config_store::describe_pansou(&pansou_list).into());
    STATE.with(|s| s.borrow_mut().pansou = pansou_list);
    ui.set_pansou_url(pansou_url.into());
    ui.set_pansou_token(pansou_token.into());

    // 数据源统一注册表（`sources.json`）：内置项 + 导入项 + 旧配置迁移。
    // 首次启动（或文件损坏）时会生成/重写一次，把 `videosources.json` / `indexers.json` 迁进来。
    let (source_file, source_needs_save) = sources::load();
    if source_needs_save {
        let _ = sources::save(&source_file);
    }
    // ⚠️ 顺序要紧：视频源视图必须**从注册表派生**，不能再去读 `videosources.json`
    //（否则「关掉一个源」不会生效，两处真源会打架）。
    let video_sources = sources::video_json_sites(&source_file);
    ui.set_video_sites((video::registry().len() + video_sources.len()) as i32);
    ui.set_tvbox_status(config_store::describe_video_sources(&video_sources).into());
    ui.set_sources_status(sources::describe(&source_file).into());
    ui.set_sub_status(sources::describe_subs(&source_file).into());
    let has_subs = !source_file.subscriptions.is_empty();
    STATE.with(|s| {
        let mut st = s.borrow_mut();
        st.video_sources = video_sources;
        st.sources = source_file;
    });
    // 启动就要把已有规则接进搜索（不然要等到下一次导入才生效）
    rebuild_rule_providers(&STATE.with(|s| s.borrow().sources.clone()));
    refresh_member_rows(ui, &STATE.with(|s| s.borrow().sources.clone()));

    ui.set_downloader_status("未配置（点「探测」或手填地址后「保存」）".into());

    // 恢复上次的界面偏好（没有文件 / 旧文件 ⇒ 全是「现状默认」：
    // Mocha · 列表缩略图 · 高亮开 · 做种降序）
    {
        let prefs = config_store::load_ui();
        apply_theme(ui, prefs.theme_mode.clamp(0, 1));
        let poster_mode = prefs.poster_mode.clamp(0, 2);
        ui.set_poster_mode(poster_mode);
        ui.set_highlight(prefs.highlight);
        STATE.with(|s| {
            let mut st = s.borrow_mut();
            st.poster_mode = poster_mode as u8;
            st.highlight = prefs.highlight;
            st.timeout_secs = prefs.timeout_secs.clamp(3, 120);
            bt_core::http::set_default_timeout(std::time::Duration::from_secs(st.timeout_secs));
            ui.set_adv_timeout(st.timeout_secs.to_string().into());
            st.concurrency = prefs.concurrency.clamp(1, 32);
            bt_providers::aggregate::set_max_concurrent(st.concurrency);
            ui.set_concurrency(st.concurrency as i32);
            st.app.merge = MergeMode::parse(&prefs.merge).unwrap_or_default();
            ui.set_merge_mode(st.app.merge.id().into());
            st.sub_subhd = prefs.sub_subhd;
            st.sub_assrt = prefs.sub_assrt;
            st.sub_zimuku = prefs.sub_zimuku;
            ui.set_sub_subhd(st.sub_subhd);
            ui.set_sub_assrt(st.sub_assrt);
            ui.set_sub_zimuku(st.sub_zimuku);
            if let Some(k) = SortKey::parse(&prefs.sort) {
                st.app.sort = k;
                st.app.sort_asc = prefs.sort_asc;
            }
        });
    }
    // 主题切换（Mocha ⇄ Latte）：换色 + 重算高亮，见 `toggle_theme`
    {
        let weak = ui.as_weak();
        ui.on_toggle_theme(move || {
            if let Some(ui) = weak.upgrade() {
                toggle_theme(&ui);
            }
        });
    }
    // 封面图模式（列表缩略图 / 详情大图 / 关闭）+ 视频详情面板
    {
        let weak = ui.as_weak();
        ui.on_pick_poster_mode(move |m| {
            if let Some(ui) = weak.upgrade() {
                pick_poster_mode(&ui, m);
            }
        });
    }
    {
        let weak = ui.as_weak();
        ui.on_pick_highlight(move |on| {
            if let Some(ui) = weak.upgrade() {
                pick_highlight(&ui, on);
            }
        });
    }
    {
        let weak = ui.as_weak();
        ui.on_apply_timeout(move || {
            if let Some(ui) = weak.upgrade() {
                apply_timeout(&ui);
            }
        });
    }
    {
        let weak = ui.as_weak();
        ui.on_pick_concurrency(move |n| {
            if let Some(ui) = weak.upgrade() {
                pick_concurrency(&ui, n);
            }
        });
    }
    {
        let weak = ui.as_weak();
        ui.on_pick_sub_site(move |id| {
            if let Some(ui) = weak.upgrade() {
                pick_sub_site(&ui, id.to_string());
            }
        });
    }
    {
        let weak = ui.as_weak();
        ui.on_pick_merge_mode(move |id| {
            if let Some(ui) = weak.upgrade() {
                pick_merge_mode(&ui, id.to_string());
            }
        });
    }
    {
        let weak = ui.as_weak();
        ui.on_toggle_group(move |idx| {
            if let Some(ui) = weak.upgrade() {
                toggle_group(&ui, idx);
            }
        });
    }
    {
        let weak = ui.as_weak();
        ui.on_open_video_detail(move |idx| {
            if let Some(ui) = weak.upgrade() {
                open_video_detail(&ui, idx);
            }
        });
    }
    {
        let weak = ui.as_weak();
        ui.on_close_video_detail(move || {
            if let Some(ui) = weak.upgrade() {
                ui.set_vdetail_open(false);
            }
        });
    }
    {
        let weak = ui.as_weak();
        ui.on_search(move |q| {
            if let Some(ui) = weak.upgrade() {
                match ui.get_mode() {
                    1 => start_video_search(&ui, q.to_string()),
                    2 => start_pan_search(&ui, q.to_string()),
                    // ① 新搜索一律从第 1 页开始
                    _ => start_search(&ui, q.to_string(), 1),
                }
            }
        });
    }
    // 磁力 / 视频 tab 切换。两个模式各有各的模型与代数围栏，互不干扰。
    {
        let weak = ui.as_weak();
        ui.on_switch_mode(move |mode| {
            if let Some(ui) = weak.upgrade() {
                close_detail(&ui);
                ui.set_mode(mode);
                ui.set_has_more(false);
                ui.set_searching(false);
                STATE.with(|s| {
                    let st = s.borrow();
                    let n = match mode {
                        1 => st.video_items.len(),
                        2 => st.pan_items.len(),
                        _ => st.app.view_rows().len(),
                    };
                    ui.set_total(n as i32);
                    let text = match mode {
                        1 => format!("在线影视：{n} 条"),
                        2 => format!("网盘：{n} 条"),
                        _ => st.status.clone(),
                    };
                    ui.set_status_text(text.into());
                });
            }
        });
    }
    // Video 行的「打开网页」：用系统浏览器打开，不内嵌、不缓存。
    {
        let weak = ui.as_weak();
        ui.on_open_video(move |idx| {
            if let Some(ui) = weak.upgrade() {
                let msg = STATE.with(|s| {
                    let st = s.borrow();
                    let Some(item) = st.video_items.get(idx as usize) else {
                        return None;
                    };
                    Some(if open_url(&item.detail_url) {
                        format!("已打开：{}", item.title)
                    } else {
                        format!("打不开这个链接：{}", item.detail_url)
                    })
                });
                if let Some(msg) = msg {
                    STATE.with(|s| s.borrow_mut().status = msg.clone());
                    ui.set_status_text(msg.into());
                }
            }
        });
    }
    // 网盘：打开链接 + 复制提取码。
    {
        let weak = ui.as_weak();
        ui.on_open_pan(move |idx| {
            if let Some(ui) = weak.upgrade() {
                open_pan(&ui, idx);
            }
        });
    }
    // PanSou 端点保存（方案 A：外部服务；地址/token 落 pansou.json）。
    {
        let weak = ui.as_weak();
        ui.on_save_pansou(move || {
            if let Some(ui) = weak.upgrade() {
                save_pansou(&ui);
            }
        });
    }
    // PanSou 探活：连不上要说清楚；连上了把「这个实例支持哪些源」报出来。
    {
        let weak = ui.as_weak();
        ui.on_probe_pansou(move || {
            if let Some(ui) = weak.upgrade() {
                probe_pansou(&ui);
            }
        });
    }
    // 影视源（TVBox 单仓导入）：导入 = 抓一次 URL + 只留 type=1 + 落盘。
    {
        let weak = ui.as_weak();
        ui.on_import_tvbox(move || {
            if let Some(ui) = weak.upgrade() {
                import_sources(&ui);
            }
        });
    }
    {
        let weak = ui.as_weak();
        ui.on_clear_tvbox(move || {
            if let Some(ui) = weak.upgrade() {
                clear_tvbox(&ui);
            }
        });
    }
    // 手写规则：测试（真跑一次）/ 保存（进注册表）
    {
        let weak = ui.as_weak();
        ui.on_test_rule(move || {
            if let Some(ui) = weak.upgrade() {
                test_rule(&ui);
            }
        });
    }
    {
        let weak = ui.as_weak();
        ui.on_save_rule(move || {
            if let Some(ui) = weak.upgrade() {
                save_rule(&ui);
            }
        });
    }
    // 订阅：添加（并立刻刷新）/ 刷新全部
    {
        let weak = ui.as_weak();
        ui.on_add_subscription(move || {
            if let Some(ui) = weak.upgrade() {
                add_subscription(&ui);
            }
        });
    }
    {
        let weak = ui.as_weak();
        ui.on_refresh_subs(move || {
            if let Some(ui) = weak.upgrade() {
                refresh_subscriptions(&ui);
            }
        });
    }
    // 目录成员：拉取定义（拉完自动重建 provider）
    {
        let weak = ui.as_weak();
        ui.on_prepare_catalog(move || {
            if let Some(ui) = weak.upgrade() {
                prepare_catalog(&ui, false);
            }
        });
    }
    // 目录成员：重拉（已缓存的也重新下载 —— 站点改版 / 目录升级后用）
    {
        let weak = ui.as_weak();
        ui.on_refresh_catalog(move || {
            if let Some(ui) = weak.upgrade() {
                prepare_catalog(&ui, true);
            }
        });
    }
    {
        let weak = ui.as_weak();
        ui.on_toggle_member(move |id| {
            if let Some(ui) = weak.upgrade() {
                toggle_member(&ui, &id);
            }
        });
    }
    // D11：启动刷一次订阅（没有订阅就直接返回，不会发请求）
    if has_subs {
        refresh_subscriptions(ui);
    }
    // ① 下一页：拿**当前** query 与页号 +1 重跑一轮。
    // ⚠️ 别在这儿自己筛"哪些站能翻页" —— 聚合层的 `resolve_targets` 在 page>1 时
    // 已经按 JS 的口径筛过了（只留 `paginated()` 的），重写一遍就是两套实现。
    {
        let weak = ui.as_weak();
        ui.on_next_page(move || {
            let Some(ui) = weak.upgrade() else { return };
            let (q, next) = STATE.with(|s| {
                let st = s.borrow();
                (st.query.clone(), st.app.page + 1)
            });
            if q.is_empty() {
                return;
            }
            start_search(&ui, q, next);
        });
    }
    // ③ 站点开关（只改状态，不自动重搜 —— 见 `toggle_site` 的注释）
    {
        let weak = ui.as_weak();
        ui.on_toggle_site(move |id| {
            if let Some(ui) = weak.upgrade() {
                toggle_site(&ui, id.to_string());
            }
        });
    }
    // #1 排序 / 分类（都是"只重排视图"，不触发搜索）
    {
        let weak = ui.as_weak();
        ui.on_pick_sort(move |id| {
            if let Some(ui) = weak.upgrade() {
                pick_sort(&ui, id.to_string());
            }
        });
    }
    {
        let weak = ui.as_weak();
        ui.on_pick_category(move |id| {
            if let Some(ui) = weak.upgrade() {
                pick_category(&ui, id.to_string());
            }
        });
    }
    {
        let weak = ui.as_weak();
        ui.on_push_row(move |idx| {
            if let Some(ui) = weak.upgrade() {
                push_row(&ui, idx);
            }
        });
    }
    {
        let weak = ui.as_weak();
        ui.on_pick_kind(move |k| {
            // ⚠️ 回调里**不能**捕获 `ui.clone_strong()` —— 回调本身存在组件里，
            // 强引用会形成环，组件永不释放。M1 的 spike 用的就是 as_weak 这套。
            let Some(ui) = weak.upgrade() else { return };
            ui.set_downloader_kind(k.clone());
            STATE.with(|s| {
                let mut st = s.borrow_mut();
                st.status = format!("下载器类型：{k}");
                sync_small(&ui, &st);
            });
        });
    }
    {
        let weak = ui.as_weak();
        ui.on_save_downloader(move || {
            if let Some(ui) = weak.upgrade() {
                save_downloader(&ui);
            }
        });
    }
    {
        let weak = ui.as_weak();
        ui.on_detect_downloader(move || {
            if let Some(ui) = weak.upgrade() {
                detect_downloader(&ui);
            }
        });
    }
    // ⑤ 索引器：加 / 清空。⚠️ 两个回调都是"改了状态就同步"，没有后台任务 ——
    // 落盘是毫秒级的小写入，不值得为它开一个 spawn。
    {
        let weak = ui.as_weak();
        ui.on_add_indexer(move || {
            if let Some(ui) = weak.upgrade() {
                add_indexer(&ui);
            }
        });
    }
    {
        let weak = ui.as_weak();
        ui.on_clear_indexers(move || {
            if let Some(ui) = weak.upgrade() {
                clear_indexers(&ui);
            }
        });
    }
    // ⑤ 每个索引器一个「停用 / 启用」—— 之前某个索引器坏了只能把全部清掉重加。
    // ⚠️ 传进来的是**身份（URL）**：找不到（界面与状态不同步）由 `toggle_indexer` 静默忽略。
    {
        let weak = ui.as_weak();
        ui.on_toggle_indexer(move |id| {
            if let Some(ui) = weak.upgrade() {
                toggle_indexer(&ui, id.as_str());
            }
        });
    }
    // 屏 03：打开详情（按 idx 取权威 Vec 的那一行）/ 关闭。
    {
        let weak = ui.as_weak();
        ui.on_open_row(move |idx| {
            if let Some(ui) = weak.upgrade() {
                STATE.with(|s| {
                    let st = s.borrow();
                    if let Some(row) = st.app.row(idx) {
                        show_detail(&ui, row);
                    }
                });
            }
        });
    }
    {
        let weak = ui.as_weak();
        ui.on_close_detail(move || {
            if let Some(ui) = weak.upgrade() {
                close_detail(&ui);
            }
        });
    }
    // 屏 03「找字幕」：只拼 URL 交给浏览器（不内置抓取）。
    {
        let weak = ui.as_weak();
        ui.on_find_subtitle(move |idx, site_id| {
            if let Some(ui) = weak.upgrade() {
                find_subtitle(&ui, idx, &site_id);
            }
        });
    }
    // 批量：勾选一行 / 全选 / 清空 / 推送 / 导出
    {
        let weak = ui.as_weak();
        ui.on_toggle_row(move |idx| {
            if let Some(ui) = weak.upgrade() {
                toggle_row(&ui, idx);
            }
        });
    }
    {
        let weak = ui.as_weak();
        ui.on_select_all(move || {
            if let Some(ui) = weak.upgrade() {
                select_all(&ui);
            }
        });
    }
    {
        let weak = ui.as_weak();
        ui.on_clear_selection(move || {
            if let Some(ui) = weak.upgrade() {
                clear_selection(&ui);
            }
        });
    }
    {
        let weak = ui.as_weak();
        ui.on_batch_push(move || {
            if let Some(ui) = weak.upgrade() {
                batch_push(&ui);
            }
        });
    }
    {
        let weak = ui.as_weak();
        ui.on_export_csv(move || {
            if let Some(ui) = weak.upgrade() {
                export_csv(&ui);
            }
        });
    }
    // 复制磁力（单条 / 批量）
    {
        let weak = ui.as_weak();
        ui.on_copy_magnet(move |idx| {
            if let Some(ui) = weak.upgrade() {
                copy_magnet(&ui, idx);
            }
        });
    }
    {
        let weak = ui.as_weak();
        ui.on_copy_selected_magnets(move || {
            if let Some(ui) = weak.upgrade() {
                copy_selected_magnets(&ui);
            }
        });
    }
}

/// #6 打印各引擎的健康度。**纯读**：不开窗口、不写文件。
///
/// 表格里**最近连空**那一列才是重点 —— "曾经空过"没有意义（关键词本来就没资源的
/// 时候也会空），"**最近连续**空手"才是"这家可能改版了"的信号。
fn print_health() {
    let records = health::read_all();
    let where_is = health::path().map_or_else(
        || "（取不到 %APPDATA%，所以没有记录）".to_string(),
        |p| p.display().to_string(),
    );

    if records.is_empty() {
        println!("还没有任何记录 —— 跑一次搜索就会开始记。");
        println!("记录位置：{where_is}");
        return;
    }

    let stats = health::summarize(&records);
    println!("共 {} 条记录 · {} 家引擎", records.len(), stats.len());
    println!("记录位置：{where_is}");
    println!();
    println!(
        "{:<18}{:>6}{:>8}{:>12}{:>10}",
        "引擎", "轮次", "空手", "最近连空", "平均条数"
    );
    for (id, s) in &stats {
        // ⚠️ 只按**最近连续**空手提示。早先空过、后来好了的不该被标记 ——
        // 那正是 `summarize` 里"有结果就打断计数"的理由。
        let flag = if s.tail_empty >= health::STALE_AFTER {
            "   ⚠ 可能已改版"
        } else {
            ""
        };
        println!(
            "{:<18}{:>6}{:>8}{:>12}{:>10}{flag}",
            id, s.runs, s.empty, s.tail_empty, s.avg_hits
        );
    }
}

/// 把**父进程的控制台**接回来。
///
/// ## 为什么需要它
///
/// release 版是 **windows 子系统**（见文件头的 `#![cfg_attr(...)]`）—— 好处是双击
/// 不弹黑框，代价是**它没有控制台**：从 cmd/PowerShell 里跑 `bt-search.exe --health`，
/// `println!` 的输出会**不知去向**。
///
/// 所以命令行模式在打印任何东西**之前**，先主动附到父进程的控制台。
/// 这是 Win32 的标准做法；只为一个函数引 `windows-sys` 不值，直接声明它。
///
/// ⚠️ **双击启动时没有父控制台** ⇒ `AttachConsole` 返回 0，什么都不发生 ✅ ——
/// 那正是我们要的：GUI 模式不该凭空造出一个黑框。
/// ⚠️ 已知的观赏性小毛病：附上去之后 shell 的提示符可能**先**出现，命令的输出跟在后面。
/// ⚠️ **`cfg(windows)` 而不是 `cfg(not(debug_assertions))`** —— 这是有意的：
/// CI 的门（`rust.yml`）跑的是 **debug** 构建，如果这段只在 release 里编译，
/// **它永远不会被编译检查**，绿灯也就不代表它能编过。
/// 让它进每一次 Windows 构建，`cargo test`/`clippy` 就都会看它。
///
/// debug 下它**会被调用**（`--selftest` 也算 CLI 模式）但什么都不发生：
/// 进程本来就有控制台，`AttachConsole` 会以 ERROR_ACCESS_DENIED 失败，无害。
#[cfg(windows)]
fn attach_parent_console() {
    #[link(name = "kernel32")]
    extern "system" {
        fn AttachConsole(dw_process_id: u32) -> i32;
    }
    /// Win32 的 `ATTACH_PARENT_PROCESS`
    const ATTACH_PARENT_PROCESS: u32 = 0xFFFF_FFFF;

    // SAFETY: 只调一个 Win32 函数，没有指针参数、没有所有权问题；
    // 失败（没有父控制台）返回 0，我们刻意忽略 —— 那是最常见的正常情况
    // （双击启动时就没有父控制台，正是我们要的效果）。
    unsafe {
        AttachConsole(ATTACH_PARENT_PROCESS);
    }
}

/// 非 Windows：没有这回事。
#[cfg(not(windows))]
fn attach_parent_console() {}

fn main() -> Result<(), slint::PlatformError> {
    // ⚠️ **必须在任何 println! 之前**：Rust 的 stdout 会缓存句柄，
    // 先打印过再 attach 就晚了（句柄已经定死）。
    let cli_mode = std::env::args().any(|a| a == "--selftest" || a == "--health");
    if cli_mode {
        attach_parent_console();
    }

    // `--selftest`：无网、无人、无窗口的**全链路**真跑（见 selftest.rs）。
    // 退出码 0 = 通过，1 = 失败 —— 这一步是 `rust.yml` 的硬门。
    if std::env::args().any(|a| a == "--selftest") {
        let ok = selftest::run()?;
        if !ok {
            std::process::exit(1);
        }
        return Ok(());
    }

    // `--health`：打印各引擎的健康度（#6），**不开窗口、纯读**。
    //
    // 为什么要有它：站点改版的失败形态是**静默返回 0 条** —— 在 UI 上和不存在的资源
    // 长得一样。这里把历史变成趋势："这家最近连续 8 次空手"是可据此行动的结论，
    // 而"这次没搜到"不是。
    if std::env::args().any(|a| a == "--health") {
        print_health();
        return Ok(());
    }

    let ui = AppWindow::new()?;
    wire(&ui);

    // #6 载入各家的健康度（最近连续空手次数）—— 启动读一次，之后每轮搜索在
    // `ui_model::apply_report` 里增量更新（那里才建 `chips`，见那边的说明）。
    // ⚠️ 读失败（没记录 / 文件坏了 / 取不到 %APPDATA%）都只是"没有历史"，不是错误。
    let stale: std::collections::HashMap<String, usize> = health::summarize(&health::read_all())
        .into_iter()
        .map(|(id, s)| (id, s.tail_empty))
        .collect();
    STATE.with(|s| s.borrow_mut().app.stale = stale);

    // ⑤ 载入用户配的 Torznab 索引器，**追加**成动态 provider（排在静态 17 家之后，
    // 与 JS 的 `[...REGISTRY, ...dynamicTorznabProviders()]` 同序）。
    //
    // ⚠️ 必须在这里做（UI 线程、第一次搜索之前）：`provider_set()` 读的是
    // `thread_local`，在 `spawn` 出来的后台线程里读会读到空的一份。
    // ⚠️ 文件坏了 / 一个都没配 ⇒ 空列表，**不影响启动**（与 config_store 同口径）。
    // ⚠️ **启动这条路也得过 `safe_http_url`** —— 此前只有 UI 的「添加索引器」过了，
    // 手改过 `indexers.json` 的人能让 `file://` / `ftp://` 进搜索路径（UI 那条就白拦了）。
    // 顺手把归一化结果写回去，下游就不必反复解析未校验的原文。
    let indexers: Vec<_> = config_store::load_indexers()
        .into_iter()
        .filter_map(|mut i| {
            downloaders::safe_http_url(&i.url).map(|u| {
                i.url = u;
                i
            })
        })
        .collect();
    // ⚠️ 启动这条路**不落盘**：只是把已有的读回来。从没配过索引器的机器不该因为
    // 启动一次就多出一个 indexers.json —— 落盘只发生在用户点「添加 / 清空」时。
    ui.set_indexer_status(config_store::describe(&indexers).into());
    rebuild_dynamic_factories(&indexers);
    // ⚠️ 必须在 `indexers` 被 move 进 STATE **之前**同步（下面那行会吃掉它）
    sync_indexers(&ui, &indexers);
    STATE.with(|s| s.borrow_mut().indexers = indexers);

    // ② 载入上次保存的下载器配置。⚠️ 这一步**绝不能拦启动** ——
    // 没有配置文件、文件被改坏、APPDATA 取不到，都只是"没配置过"。
    // 参数 / 环境变量一个都没有 ⇒ 用户重填一次就能继续用。
    if let Some((kind, cfg)) = config_store::load() {
        ui.set_downloader_kind(kind.as_str().into());
        ui.set_downloader_url(cfg.url.clone().into());
        // ⚠️ 回填时要把 `Config` 拆回**界面上的两个框**：
        // token 类客户端（aria2 / Gopeed）用"密码 / token"那一个框，用户名框留空 ——
        // 与 `save_downloader` 的写方向必须**对称**，否则来回存两次会把凭据搬家。
        let (user, secret) = if downloaders::meta_of(kind).auth == downloaders::Auth::Token {
            (String::new(), cfg.token.clone())
        } else {
            (cfg.user.clone(), cfg.pass.clone())
        };
        ui.set_downloader_user(user.into());
        ui.set_downloader_secret(secret.into());
        STATE.with(|s| {
            let mut st = s.borrow_mut();
            st.downloader = Some((kind, cfg));
            st.status = format!("已载入上次的下载器配置：{}", kind.as_str());
            sync_small(&ui, &st);
        });
    }

    // 启动即同步一次右栏 / 分类 / 排序 / 页码。
    //
    // ⚠️ 上面那条路径只在「配过下载器」时才调 `sync_small`（见 3816 起的 if），
    // 于是**全新机器**（没有 config.json）启动后：分类与排序 chips 是空的、
    // 页数显示 0 —— 要等用户第一次搜索或切一次主题才补上。
    // 2026-12-04 真机看到的就是「分类 / 排序」两行只剩标签。这里补一次，
    // 代价是一次小模型重建（十几项），远小于用户看到半张空界面的困惑。
    STATE.with(|s| {
        let st = s.borrow();
        sync_small(&ui, &st);
    });

    ui.run()
}

#[cfg(test)]
mod rule_wiring_tests {
    use super::*;

    fn entry(
        id: &str,
        adapter: sources::Adapter,
        kind: sources::Kind,
        enabled: bool,
        rule: Option<serde_json::Value>,
    ) -> sources::SourceEntry {
        sources::SourceEntry {
            id: id.to_string(),
            name: format!("名-{id}"),
            kind,
            adapter,
            builtin: false,
            enabled,
            group: None,
            url: Some("https://share.dmhy.org".to_string()),
            r#override: false,
            rule,
            members: Vec::new(),
        }
    }

    fn rule_json() -> serde_json::Value {
        serde_json::json!({
            "base": "https://share.dmhy.org",
            "search": { "path": "/topics/list", "inputs": { "keyword": "{{ .Keywords }}" } },
            "rows": "table tbody tr",
            "fields": { "title": { "selector": "a" } }
        })
    }

    #[test]
    fn only_enabled_bt_html_rules_become_providers() {
        let file = sources::SourcesFile {
            sources: vec![
                entry(
                    "rule:ok",
                    sources::Adapter::HtmlRule,
                    sources::Kind::Bt,
                    true,
                    Some(rule_json()),
                ),
                // 关掉的不算
                entry(
                    "rule:off",
                    sources::Adapter::HtmlRule,
                    sources::Kind::Bt,
                    false,
                    Some(rule_json()),
                ),
                // 视频源不算（规则只用于 BT 聚合）
                entry(
                    "rule:video",
                    sources::Adapter::HtmlRule,
                    sources::Kind::Video,
                    true,
                    Some(rule_json()),
                ),
                // 不是规则适配器
                entry(
                    "tvbox:x",
                    sources::Adapter::MaccmsJson,
                    sources::Kind::Bt,
                    true,
                    None,
                ),
                // 规则体坏了 → 静默跳过（不能因为一条坏规则让搜索起不来）
                entry(
                    "rule:broken",
                    sources::Adapter::HtmlRule,
                    sources::Kind::Bt,
                    true,
                    Some(serde_json::json!({"base": "ftp://x/"})),
                ),
            ],
            ..Default::default()
        };

        let factories = rule_factories(&file, &std::collections::HashMap::new());
        assert_eq!(factories.len(), 1);
        let p = (factories[0])();
        assert_eq!(p.id(), "rule:ok");
        assert_eq!(p.name(), "名-rule:ok");
    }
}

#[cfg(test)]
mod breaker_tests {
    use super::*;

    fn rule_source() -> sources::SourceEntry {
        sources::SourceEntry {
            id: "rule:ok".to_string(),
            name: "规则".to_string(),
            kind: sources::Kind::Bt,
            adapter: sources::Adapter::HtmlRule,
            builtin: false,
            enabled: true,
            group: None,
            url: Some("https://share.dmhy.org".to_string()),
            r#override: false,
            rule: Some(serde_json::json!({
                "base": "https://share.dmhy.org",
                "search": { "path": "/topics/list", "inputs": { "keyword": "{{ .Keywords }}" } },
                "rows": "table tbody tr",
                "fields": { "title": { "selector": "a" } }
            })),
            members: Vec::new(),
        }
    }

    #[test]
    fn a_tripped_rule_is_skipped_without_touching_the_config() {
        let file = sources::SourcesFile {
            sources: vec![rule_source()],
            ..Default::default()
        };

        let mut stale = std::collections::HashMap::new();
        stale.insert("rule:ok".to_string(), health::STALE_AFTER);
        assert!(rule_factories(&file, &stale).is_empty(), "达到阈值应熔断");
        // 配置一个字都没改（熔断是运行期事实，不是用户意图）
        assert!(file.sources[0].enabled);

        // 差一次仍参与
        stale.insert("rule:ok".to_string(), health::STALE_AFTER - 1);
        assert_eq!(rule_factories(&file, &stale).len(), 1);
    }
}
