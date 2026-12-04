# UI 设计规格（Ardot 稿 · 屏 01 / 02 / 03）

> **这份文件解决什么问题**：设计稿（Ardot「BT 聚合搜索 · Rust 界面重设计」）**没有进仓库** ——
> 没有 spec、没有切图。于是「这版设计到底实现了没有 / 实现得和规划一样吗」只能靠翻三个 commit
> 的说明反推。本文把设计要点固化成可对照的文字，并诚实列出**没做的那几项卡在哪**。
>
> 落地轮次：`P1 4d9848c` / `P2 71eba76` / `P3 7a91572`，经 PR **#3** 合入 `main`，自 `v0.4.1-beta` 起生效。
> 代码位置：`crates/bt-app/ui/app.slint`（布局/色）、`crates/bt-app/src/ui_model.rs`（文案/数值）、
> `crates/bt-app/src/main.rs`（→ UI 属性的接线）。

## 1. 状态总览

| 设计项 | 状态 | 备注 |
|---|---|---|
| 屏 01 主界面重排（顶栏 / 搜索区 / 结果 + 右栏 / 状态栏） | ✅ | `app.slint` 主体 |
| 网盘模式入口（此前 UI 上点不到） | ✅ | `app.slint:681` |
| 分类 chips 横排到搜索条下方 | ✅ | `app.slint:745`，含溢出兜底 |
| 排序 chips 移到搜索区第二行右侧 | ✅ | P2 时从右栏搬出 |
| 右栏三卡：引擎扫描 / 下载器 / 本次统计 | ✅ | `app.slint:1349 / 1404 / 1437` |
| 关键词高亮改 yellow（`#f9e2af`） | ✅ | `Theme.hl`，`app.slint:116` |
| 屏 02 海报式空态（132px 水印 + 双行 40px） | ✅ | `app.slint:1105` |
| 批量操作条改列表内浮层（460×44，不挤列表） | ✅ | `app.slint:1268` |
| 屏 03 详情面板：**指标 2×2** | ✅ 2026-11-27 补 | 做种 / 下载 / 大小 / 文件数 |
| 封面图（**三档**：列表缩略图 / 详情大图 / 关闭） | ✅ 2026-12-03 实现（待真机看） | 设置里切；见 §5.1 |
| 主题切换 Mocha / Latte | ✅ 2026-12-03 实现（待真机看） | 顶栏「亮色 / 暗色」按钮，见 §5.2 |

## 2. 布局骨架（屏 01）

| 区域 | 规格 |
|---|---|
| 窗口 | **1100 × 680**（0.5.2 起；原 1280 × 832 在 150% 缩放的 2560×1600 上装不下，见 `docs/SELFCHECK-0.5.2-beta.md` P1） |
| 顶栏 | 标题 + `磁力 / 视频 / 网盘` 三 tab（`mode: 0/1/2`）+ `设置` 开合 |
| 搜索区第一行 | 输入框（占位随 mode 变）+ 搜索按钮 |
| 搜索区第二行 | `分类` chips 横排 → 弹性占位 → `排序` chips（分类多时先挤弹性占位，不画到窗口外） |
| 主体 | 结果列表（左，自适应）+ 右栏（**300px**） |
| 右栏顺序 | 卡1 引擎扫描 → 卡2 下载器 → 卡3 本次统计（2×2）→ `逐站状态` 列表占剩余高度 |
| 详情面板 | **460px**，占右栏位置；与右栏用 `if` 互斥 |
| 批量条 | 列表内浮层 **460×44**，`x = (parent.width - 460) / 2`，`y = parent.height - 60` |
| 设置区 | 默认**收起**；内含 数据源 / 导入源 / 规则 / 订阅 / 目录 / 成员 + 站点开关 + 下载器 + 索引器 |

⚠️ **详情面板与右栏必须用 `if` 而不是 `visible:`** —— `visible: false` 仍然占 460px 宽，
会把结果列表压到最小宽度（`app.slint:1336` 有这条注释）。这是 `fix/slint-visible-layout` 那次踩过的坑。

## 3. 字号梯度

设计稿定义：**40 海报 / 21 做种 / 17 面板 / 14 列表 / 11 元信息 / 9 标签**。

代码里的实际分布（2026-11-27 统计 `font-size:` 出现次数）：

| 字号 | 次数 | 用在哪 |
|---|---|---|
| 132px | 3 | 屏 02 空态巨型水印（`surface0` + `opacity 0.30`，绝对定位不参与布局） |
| 40px | 6 | 屏 02 双行主标题（300 字重 / 700 `mauve`） |
| 20px | 1 | 列表里的做种数（整行的视觉锚点）—— 设计稿写 21，实现取 20，**不打算改** |
| 17px | 2 | 详情面板标题、设置区标题 |
| 14px | 3 | 列表标题 |
| 13px | 10 | 指标值（三卡 2×2、详情 2×2） |
| 12px | 4 | 少数按钮/输入 |
| 11px | 35 | 元信息（下载器卡、详情 meta、按钮文字） |
| 10px | 12 | 小标签、INFOHASH、磁力串 |
| 9px | 15 | 卡标题、指标下方的说明字 |

## 4. 配色（Mocha 定稿，单主题）

`export global Theme`（`app.slint:94`）。语义色由 Rust 侧算好再灌进属性，`.slint` 里不写统计逻辑。

| token | 值 | 用途 |
|---|---|---|
| `crust` / `mantle` / `base` | `#11111b` / `#181825` / `#1e1e2e` | 三层背景（窗口 / 面板 / 卡片） |
| `surface0` / `surface1` | `#313244` / `#45475a` | 描边、水印、分隔 |
| `dim` / `sub` / `subtext` / `text` | `#585b70` / `#7f849c` / `#a6adc8` / `#cdd6f4` | 四级文字 |
| `mauve` | `#cba6f7` | 屏 02 主标题后半句 |
| `green` / `ok` | `#a6e3a1` | 做种数、进度条、成功 |
| `err` | `#f38ba8` | 失败数、错误 |
| `yellow` / **`hl`** | `#f9e2af` | **关键词高亮定稿色**（peach 已不再用于高亮） |
| `accent` | `#89b4fa` | 主操作、来源标签 |
| `peach` / `blue` / `maroon` | `#fab387` / `#89b4fa` / `#eba0ac` | 保留，非高亮用途 |

⚠️ **高亮色是烘进 markup 的**（`highlight.rs:15`、`main.rs:348`）：换主题必须**整体重建**行模型，
不是改几个颜色值 —— 见 §5 的主题切换。

## 5. 没做的两项（诚实清单）

### 5.1 详情面板「封面图」

- **为什么没做**：数据层没有封面字段。`TorrentResult`（`crates/bt-core/src/normalize.rs:519`）15 个字段里既没有 `cover` 也没有 `poster`，BT 搜索结果天然只有标题/磁力/做种这些。
- **要做的前提**：先决定封面从哪来 —— 影视模式（MacCMS JSON 源）可能带 `vod_pic`，网盘模式没有；BT 结果基本拿不到。可行路线是**只在线影视/网盘行显示封面**，BT 行显示占位。
- **代价**：扩 `TorrentResult` 会牵动 M6 差分门（`scripts/diff/canonical.cjs` 的 `FIELDS` 必须同步），以及 24 家 provider 的测试期望值。不是一次能顺手做掉的小改。

**决策（2026-11-27）：本次不做，范围已收窄。** 真要做的顺序是：

1. 只在**影视 / 网盘**两类行显示封面（BT 行显示占位方框）—— BT 结果天然没有图，硬凑反而更丑。
2. 数据上**不要**动 `TorrentResult`：另开一个 `poster: Option<String>` 在 `VideoRow` / `PanRow` 上就够了（这两类行的结构本来就和 BT 行分开，见 `app.slint:48`）。
3. 这样 M6 差分门（只比 BT 的 15 个字段）**完全不受影响** —— 这是把「大改」拆成「不动门」的关键。
4. 还需要一次真机确认：封面异步加载会造成行高抖动（Slint 里图片加载完不会自动重排时尤其明显），得先定占位尺寸。

**数据层已先行（2026-12-03）**：`VideoItem.poster: Option<String>` 已加，
JSON 源解析 `vod_pic`（相对路径按 api 主机补全）、HTML 源解析卡片里的 `<img src>`（含 `data-src` 兜底），
都归一成**绝对 URL**；拿不到就是 `None`（不拿站点 logo 凑）。有单测钉着。

**渲染方案（2026-12-03 查官方文档后定，不靠猜）**：走 `Image::load_from_data(bytes, Some("jpg"))`
—— [docs.rs/slint · Image](https://docs.rs/slint/latest/slint/struct.Image.html) 的签名是
`load_from_data(data: &[u8], format: Option<&str>) -> Result<Image, LoadImageError>`，
注明 *Available on crate feature `image-decoders`*。配套新增 `bt_core::http::get_bytes`（拉原始字节）。

| 方案 | 结论 |
|---|---|
| `Image::load_from_path` + 自己落临时文件 | 能用，但要多管一份磁盘缓存（目录 / 过期 / 清理），没换来任何好处 |
| 自己解码（`image` crate）+ `Image::from_rgba8` | 能用，但 `from_rgba8` 要 `SharedPixelBuffer<Rgba<u8>>`，多一层像素类型转换；解码本来也不用自己写 |
| **`load_from_data` 直接吃字节** | ✅ 选它：不落盘、不自己解码、不做两次转换 |

体积核过：`image 0.25.10`（连同 `png` / `zune-jpeg` / `gif`）**本来就在 `Cargo.lock` 里**
—— `i-slint-core` 依赖它 ⇒ 不需要新增直接依赖，也不动 S1 的 25MB 回归门。

⚠️ 留给 CI 确认一件事：bt-app 的 `slint = "1.18"` 没写 `features`，`image-decoders` 是否在默认特性里
（从依赖图看是开着的）。若 CI 报该 feature 缺失，显式加 `features = ["image-decoders"]` 即可（不新增包）。

**已实现（2026-12-03）—— 三档，设置里切**

| 档 | 行为 |
|---|---|
| **列表缩略图**（默认） | 视频列表每行左侧一张 44×62 小图（固定框，图没到也占位 ⇒ 行高不跳）；一次给前 30 行排队 |
| **详情大图** | 行上有「详情」按钮 → 右侧 460 宽面板 + 260px 固定高度大图（`image-fit: contain`） |
| **关闭** | 完全不加载（连「详情」也不拉图），省流量 |

实现要点：`spawn_poster` 后台 `get_bytes` → `Image::load_from_data` → `invoke_from_event_loop` 回 UI 线程
写模型；内存缓存按 URL 去重（`poster_cache()`）；**代数围栏**（`video_gen`）挡住上一轮的图写进新列表；
失败静默。切档只改 `show-poster`，用 `set_row_data` 就地改，不重建模型。

### 5.2 主题切换 Mocha / Latte

- **为什么没做**：高亮色烘进 markdown markup（`highlight.rs:15`），换主题必须**整体重建**所有行的`title_markup`；而且 Latte（浅色）整套色表 + 对比度要重新定，属于设计工作量，不只是加个开关。
- **落地路径**：`Theme` global 改成可切换（两条 `out property` 组或一个 `theme-mode` + 三元），Rust 侧在切换回调里重建行模型并重推（`push_row` 已有重建路径，但要确认滚动位置不被重置）。
- `AGENTS.md:1948` 也把「亮色主题」列在未做清单里，两处口径一致。

**评估结论（2026-11-27）：能分两步走，成本可控，但不在本次发版内。**

| 步 | 做什么 | 风险 |
|---|---|---|
| 1. 色表可切换 | `Theme` 的 20 个 `out property` 改成 `in-out property`，加一个 `theme-mode: 0/1`；Rust 侧一个 `apply_theme(ui, Latte)` 批量 set | 低。纯值替换，所有 `Theme.xxx` 引用不用改 |
| 2. 高亮重建 | 切主题后遍历权威 `Vec<TorrentResult>`，用**新 accent** 重算每行 `title_markup`，再用 `VecModel::set_row_data(idx, …)` **就地替换** | 中。⚠️ 必须就地替换，**不能整体重建**（重建会把用户滚动位置打回顶部）；`RowData::from_result` 本来就收 `accent` 参数，这一步不需要改签名 |

**为什么不是「顺手改几个颜色值」**：`highlight_markup` 把颜色烘进 markdown（`highlight.rs:15`），
第 2 步才是真正的工作量；而且 Latte 的对比度得有人眼过一遍（浅色下 `dim #585b70` 与 `text #cdd6f4` 都要换值）。
估计 ~150 行 + 一次出包真机看，**建议单开一次带 CI 的迭代**，别和发版混在一起。

**✅ 已实现（2026-12-03，按上表两步走）**

| 步 | 实际做法 |
|---|---|
| 1. 色表可切换 | `Theme` 的 21 个 property 从 `out` 改成 **`in-out`**（`out` 是只读的，Rust 一个都 set 不进去）；根组件加 `theme-mode: 0/1`；`main.rs::apply_theme(ui, mode)` 一次灌 21 个值（Mocha / Latte 两张 21 元表） |
| 2. 高亮重建 | `main.rs::toggle_theme` → `st.accent` 换新色 → `AppState::rehighlight(query, accent)` 重算所有 `title_markup` → **逐条** `set_row_data` 就地替换（不重建模型，滚动位置不动） |

⚠️ 还差一次**真机确认**（CI 只证明能编译 + `--selftest` 不崩）：
浅色下 21 个 token 的人眼对比度（`dim #9ca0b0` 压在 `base #eff1f5` 上偏淡），
以及切主题时列表是否真的不跳位。

## 6. 怎么验（CI 验不了的部分）

1. **CI 只保证编译 + `bt-app --selftest`**（12 条断言，走同一套 `wire(ui)`）。**布局正确性 CI 断言不了** ——P2 那次就是 CI 红（`vertical-alignment: end` 不存在）、P3 才修。
2. 真机按 [`docs/E2E-CHECKLIST.md`](E2E-CHECKLIST.md) 走：§1 冷启动、§6 回归里有高亮/滚动/面板开合，
   详情面板 2×2 指标在 §6 的详情条目里勾。
3. 改 UI 的流程：对照本文件 → 改 → 推 CI 等编译 → **出包真机看**。本机没有 cargo，别指望 `cargo check`。

## 7. 变更记录

| 日期 | 变更 |
|---|---|
| 2026-12-03 | 主题切换落地（`Theme` 改 in-out + 顶栏按钮 + 就地重建高亮）；屏 03 封面图仍未做 |
| 2026-11-27 | 建文件（把 Ardot 稿要点文字化 + 两张状态表）；同日补屏 03 的 2×2 指标（做种/下载/大小/文件数） |
| 2026-10-28 ~ 10-29 | P1/P2/P3 落地，PR #3 合入，随 v0.4.1-beta 发布 |