# NeoLogger 架构设计

一个 Notepad++ 风格的日志分析工作台：多文件按时间合并、多级过滤子视图、书签、关键词高亮、可插拔的模块日志插件、会话持久化、tail 跟随、文本选择与自动换行。

## 1. 设计目标与非目标

| 目标 | 实现方式 |
| --- | --- |
| 大文件不卡顿 | mmap 零拷贝 + 行起始索引 + 虚拟化渲染，只处理可视行 |
| 多文件统一时间轴 | 插件负责时间解析，`k` 路稳定归并 |
| 多级过滤 | 不可变视图树，子视图物化父视图的行引用 |
| 书签跨视图稳定 | 书签以物理位置 `(DocId, line)` 为键，而非视图行号 |
| 模块差异可扩展 | `LogPlugin` trait + 注册表自动探测 + JSON 声明式插件 |
| 大结果集过滤省内存 | 根坐标位图或稀疏行号，子视图完全命中时共享父掩码 |
| 工作现场可恢复 | 视图树/书签/规则/当前标签序列化为 JSON |
| 日志实时增长与轮转 | 文件通知与定时检查，后台读取增量，重写时重建受影响视图 |
| 纯 Rust、单进程 | eframe/egui 立即模式 GUI，无 Node/WebView 依赖 |

非目标（当前版本）：写入/编辑日志、跨进程二进制插件（dylib 热加载）、嵌入式脚本、全文索引与搜索替换。

## 2. 工作区划分

```
neo_log/
├── crates/core       neolog-core    纯逻辑库：文档、时间、合并、过滤、样式、会话、视图树、位图、快照
├── crates/plugins    neolog-plugins 内置插件：MCAP / Syslog / Generic / ROS 2 / Python logging / JSON Lines + JSON 声明式插件
├── crates/app        neolog-app     egui 桌面应用（bin: NeoLogger）
└── examples/plugins  动态插件 JSON 示例
```

依赖方向严格单向：`app → plugins → core`。`core` 不依赖 GUI，可单独用于 CLI 或测试。

```
┌─────────────────────────── crates/app (egui) ───────────────────────────┐
│ main.rs  窗口/DPI                                                       │
│ app.rs / app/tabs.rs   菜单、嵌套标签、视图树、过滤/查找栏、侧栏抽屉 │
│ log_view.rs  虚拟化行渲染、软换行、列对齐、文本选择、双击取词、折叠       │
│ stats.rs  统计页面（级别/模块/时间直方图/间隙）                          │
│ config.rs 配置目录/会话读写            theme.rs 字体（含 CJK）           │
│ demo.rs  示例日志                                                       │
└───────────────────────────────┬─────────────────────────────────────────┘
                                │ Session API
┌───────────────────────────────▼─────────────────────────────────────────┐
│ crates/plugins：McapPlugin · SyslogPlugin · GenericPlugin · Ros2Plugin · PythonLogPlugin│
│                 JsonLinesPlugin · DeclarativePlugin（JSON，运行时加载）  │
└───────────────────────────────┬─────────────────────────────────────────┘
                                │ LogPlugin trait
┌───────────────────────────────▼─────────────────────────────────────────┐
│ crates/core                                                             │
│ source.rs  LogDoc / LineRef / DocId      time.rs   时间解析与格式化      │
│ mcap.rs    MCAP 解码、目录、属性历史投影                                  │
│ mcap_analysis.rs  时序/频率/时钟偏差/事件关联/规则异常纯分析层               │
│ merge.rs   k 路稳定归并                  matcher.rs 大小写不敏感匹配      │
│ filter.rs  查询 DSL → Filter             style.rs  HighlightRule/样式     │
│ plugin.rs  LogPlugin / PluginRegistry    text.rs   双击取词               │
│ bits.rs    位图过滤（rank/select）       persist.rs 会话快照/恢复         │
│ session.rs Session：文档、视图树、书签、规则的总协调者                    │
└─────────────────────────────────────────────────────────────────────────┘
```

## 3. 核心数据模型

### 3.1 物理层：`LogDoc`（[source.rs](crates/core/src/source.rs)）
- [原文与解码](crates/core/src/source/blocks.rs) 使用原始字节偏移。合法 UTF-8 直接借用只读映射，首行跳过 BOM。GB18030、UTF-16 LE/BE 和跟随模式以行首所在的 64 KiB 区间分块，长行单独处理。每个文档的 LRU 默认保留 4 MiB 解码结果。可见行持有共享块引用，淘汰后仍可安全使用。未缓存的行需要原文件可读。
- [行与时间索引](crates/core/src/source/compact.rs) 每 1,024 行共享偏移基准，页内使用 u32，超出范围时只将该页升级。每 256 行按实际时间分布选择等差序列、重复区间、可无损还原纳秒的 16/32 位差值或原始 i64。没有时间戳时省略时间页，并按单行处理。事件起点仍使用位图。堆栈续行继承上一条时间，文件头缺时间的行归入首个事件。
- 级别占低 3 位，模块使用字典编号。前 31 个模块与级别共用一字节，之后再分配高字节。超过 8,190 个模块或 256 字节的模块名回退到插件解析。仅依赖级别、模块、时间和书签的条件可跳过正文读取。ROS 2、Python 和 JSON Lines 的建索引路径合并了相同的前缀或 JSON 解析。
- [磁盘索引](crates/core/src/source/disk.rs) 对至少 1 MiB 的普通文件启用。规范路径的散列定位 `.nli`，校验版本、创建时间、长度、修改时间、原文与索引 CRC32、编码、插件 ID、插件版本及日期基准。动态插件的版本取自 JSON 配置。每行记录 14 字节，包含偏移差值、事件标志、时间与字段编码。重开时重建内存压缩页。追加后验证旧前缀并从末尾未完整行续建，再替换整个索引文件。超过缓存容量或单行偏移差值超过 31 位时跳过写入。当前版本不将正文写入缓存，模块名会保留在字典中。
- 写入使用同目录临时文件和重命名，缓存不可用时仍能正常打开。新增索引后按最近使用时间清理，默认总预算 512 MiB。自定义 Rust 插件需实现 `index_version()` 才会复用磁盘索引，解析语义改变时须更新版本。
- `LineRef { doc: DocId, line: u32 }`是全局稳定的物理行引用。

### 3.2 视图层：`ViewNode` 与 `Rows`（[session.rs](crates/core/src/session.rs)）

```rust
pub enum Base { Doc(DocId), Merged(Vec<DocId>), View(ViewId) }
pub enum Rows {
    Doc(DocId),                        // 整篇文档，零物化
    List(Arc<Vec<LineRef>>),           // 合并结果
    Bits(BitRows),                     // 文档或时间轴坐标中的命中位置
}
pub struct BitRows { source: BitsSource, bits: Arc<Bitmap> }
pub enum BitsSource { Doc(DocId), List(Arc<Vec<LineRef>>), Parent(Arc<Rows>) }
pub struct ViewNode {
    id, title, query, pinned,
    base: Base,
    filters: Query,
    rows: Rows,
    parent: Option<ViewId>,
    children: Vec<ViewId>,
}
```

- 顶层视图有两种：文档视图 `Base::Doc`、合并视图 `Base::Merged`。
- 任意视图都可以 `fork_view` 派生 `Base::View(parent)` 的子视图，层级不限。
- `Rows::Doc` 指向整篇文档，完全不物化；合并视图物化为 `Arc<Vec<LineRef>>`。
- session/scan.rs 按父结果的有效位置顺序扫描。新掩码直接引用原文档或共享的合并列表。Bitmap::positions 顺序迭代，select 与 count_before 负责跳转。稀疏结果直接保存有序行号，密集结果保存位图与秩表。
- `Rows::len` 对位图返回 `count_ones()`（session.rs:78），而不是候选行数。
- 子视图的空过滤直接克隆父视图的 `Rows`（含 `Arc`），零分配。
- 后台编辑以 Session::revision() 验证快照是否过期。界面分别跟踪 rows_rev、content_rev、bookmark_rev、highlight_rev。appended_after 记录上次行版本和可复用的前缀长度。普通追加不触发结构快照写盘。

每个文件或合并标签对应一个根视图。每个节点可以继续创建自己的子标签。

```
标签页：合并视图 (root)            标签页：文档 A (root)
└── level>=warn (child)            └── module:planner
    ├── re:timeout (grandchild)
    └── bm: (grandchild)
```

应用侧用两份状态描述导航：`active: Vec<ViewId>` 是“活动标签页的根 → 当前叶”路径，`leaves: HashMap<ViewId, ViewId>` 记住每个根视图上次停留的叶子。切换标签页时 `activate_root` 通过 `resolve_leaf` 取回叶子（叶子已被删除或换了根就回退到根本身），再用 `view_path()`（session.rs:186）重建 `active`。因此标签页本身不需要额外的绘制层级，`active` 仍然是所有“当前视图”逻辑（过滤栏、查找、统计、复制、书签）的唯一入口。

### 3.3 装饰层

| 机制 | 数据 | 作用范围 | 备注 |
| --- | --- | --- | --- |
| 插件行样式 | `RowStyle` | 文档（随插件） | 级别着色、错误行背景、粗体 |
| 高亮规则 | `HighlightRule` | Global / Doc / Plugin | 关键词行背景、文字着色/加粗 |
| 书签 | 文档到事件首行的 RowSet，按行号兼容旧会话 | 文档 | 恢复时将同一事件的多行标记合并 |
| 选中行 | `Option<LineRef>` | 应用 | 状态栏显示文件/行号/时间 |
| 文本选区 | `Selection { anchor_row, anchor_byte, focus_row, focus_byte }` | 应用 + 当前视图 | 跨行时为多个字节区间；视图/过滤切换即清空 |

`RuleScope`（style.rs:50）决定规则命中哪些文档；`Session::rules_for`（session.rs:632）在渲染时按 `(DocId, plugin_id)` 过滤。规则保存匹配器（字面量或正则）与 `TextStyle`（前景色/粗体）以及可选的整行背景色。

## 4. 关键流程

### 4.1 打开文件

```
rfd 选择 / 拖拽 / Ctrl+O
  → loader.rs 后台按选择顺序打开，支持进度与取消
      → LogDoc::open_progress（编码识别、行索引）
      → PluginRegistry::detect(path, sample)   // sniff 分数最高且 > 0
      → Session::prepare_document（时间填充、事件边界位图）
  → Session::attach_prepared → Session::create_doc_view（Rows::Doc）
  → App 切换到该视图
```

### 4.2 合并

```
勾选文档 → 合并所选
  → Session::create_merged_view
      → merge_docs：BinaryHeap<Reverse<(time_ns, doc_order, line)>>
      → Rows::List(merged)
```

合并时以时间、文档传入顺序和物理行号稳定排序。内部时间倒序的文本文件先生成按时间排列的索引，单文件阅读仍保持原始顺序。

### 4.3 派生 / 更新子视图（过滤）

```
过滤框输入 / 右键筛选 / 同级标签行 ＋ → 派生子视图
  → parse_query → Query
  → compute_rows(Base::View(parent), filters)
      → 从 parent.rows 逐行构造 MatchCtx { text, plugin, time, bookmarked }
      → 求值布尔表达式，展开上下文与命中事件
      → 在根坐标设置命中位，finish() 建立秩表或稀疏行号
      → Rows::Bits { source: Doc 或 List, bits }
```

替换过滤条件会重算该节点及后代。切换插件重建对应文档的时间与事件索引，以及依赖该文档的视图树。大视图派生、替换、反过滤、查找、折叠、换行和统计使用后台工作队列，切换条件后取消旧任务。后台使用共享只读快照，界面按请求与版本校验结果。详见 [普通日志性能报告](PERFORMANCE.md)。

应用的 app/tabs.rs 按活动路径计算标签行。当前节点有子视图时展示它的子标签，否则从父节点开始。只渲染一行直接子视图。左侧路径逐级回退，› 展开同级分支，较深的路径可通过视图树访问。文件、阅读方式和跟随共用一行，在窄窗口自动折叠阅读选项。视图树只在打开时遍历当前文件，按折叠状态生成可见节点并虚拟化绘制。

leaves 从文件级记忆扩展为每个祖先到最后访问视图的映射。切换分支恢复上次位置，点「全部」、Alt+↑ 或直接点树节点精确定位。关闭会移除对应子树，清理导航和分屏引用，并将指向失效节点的记忆改到其父级。固定标签及其祖先不能直接关闭。核心库 session/tabs.rs 按同级维护顺序和固定分组，复制标签仅克隆当前节点与共享行索引。快照按显示顺序写入，恢复时按编号建立依赖，再按原显示顺序挂载子节点。旧会话缺省为未固定。

### 4.4 渲染（每帧）

```
App::update
  → top panel（文件行 + 0 至 2 行嵌套标签 + 可收起的过滤栏）→ bottom status → central 日志
  →（浮层）侧栏抽屉（Order::Middle，覆盖日志左侧，不参与布局）
  → F7 普通日志工作台（查找、统计、字段历史、数值曲线共用底部区域或浮窗）
  → log_view::show
      → 非换行：ScrollArea::show_rows(row_height)，只构建可视行
      → 换行：ScrollArea::show_viewport + WrapCache 前缀和，按可视窗口反查逻辑行
      → 折叠：ScrollArea::show_rows 作用于 FoldCache.count（折叠后可见条目数）
      → 列对齐：表头 + ScrollArea::show_rows，每行按 ColumnLayout 分栏绘制
      → 对每个可视行：
          RowCache 命中 → 绘制缓存 galley
          →（首次出现）插件 RowStyle + 规则 + 查找 span → LayoutJob → galley 入缓存
          → 选中覆盖 → 文档色条 → 书签圆点 → 行号 → 查找命中底色
      → 点击/双击/拖拽命中 → Response 回传 App
```

- 行高 = `fonts.row_height(monospace(font_size)) + 2`；字号来自 `App::font_size`（`Ctrl+滚轮`），行高、行号栏宽度与换行列宽都随之变化。
- 查找命中由 `Needle::find_all` 生成 `FIND_BG` 背景 `StyledSpan`，叠加在插件装饰与高亮规则之上；与过滤互不影响。
- 折叠模式下 `Scroll::Row` 先经 `entry_of_row` 映射为折叠条目下标，保证查找/跳转仍能定位到目标行所在组。
- 列对齐模式下每个单元格单独布局 galley 并按列裁剪；选区、装饰与查找 span 都先映射到单元格局部字节再绘制，命中后再换算回整行字节。
- `LayoutJob` 按 `StyledSpan` 边界切分，粗体使用独立字体族 `mono-bold`（theme.rs），因此插件/规则可以混合颜色与字重。
- `RowCache`（log_view.rs）按 `(LineRef, revision, 字号, 查找键)` 缓存每行的 `RowStyle`、装饰/规则/查找 span 与整行 `Arc<Galley>`：滚动时同一行只做一次哈希查找，选中的行不重新装饰。`SearchMatcher::key()` 由查询与选项哈希得到，保证查找条件变化时失效；`revision` 覆盖行文本、规则、书签与视图重算。换行/列对齐模式复用 span 与样式，各自按分栏重新布局；缓存按帧淘汰，上限 2048 行 / 1024 个 galley。
- 双击用 `galley.cursor_from_pos(local).ccursor.index` 得到字符索引，再由 `word_at_char`（text.rs）取出 token；对 CJK 按字符而非字节处理。
- 行号栏左侧 22px 用于点击切换书签；双击不会误触书签。

### 4.5 软换行

`WrapCache`（log_view.rs:92）缓存两列数据：每逻辑行的视觉行数 `counts`、前缀和 `prefix`（u64）。列宽由 `(可用宽度 - 行号栏 - 24) / 'M' 字符宽` 估算，行内宽度用 `unicode-width` 逐字符累计，CJK 记 2 列。

```
revision/视图/列宽变化
  → ensure：逐行 wrap_count 填 counts，累加 prefix
滚动
  → total_visual = prefix[rows]
  → 可视 visual 起点 → row_at_visual 二分反查逻辑行
  → 每个逻辑行按 wrap_segments 切成多个 galley 段，段间绘制选区与书签
```

复杂度 `O(N)` 只在键变化时重建；滚动帧为 `O(可视段)`。代价是列宽是估算值，组合字符/emoji 可能与实际排版相差 1 列。

### 4.6 文本选择与复制

- 每个可视行以 `Sense::click_and_drag` 交互；`drag_started` 时记录拖拽模式（文本 / 整行）并建立锚点，之后的每一帧由 `extend_drag` 按全局指针位置更新焦点行与字节；`Shift+点击` 以原锚点扩选。拖拽模式放在 egui 临时数据里（键为 `ui.id().with("log-drag-mode")`），因此跨行、跨帧都能延续，松开主键即清除。
- 拖拽起点在文本区是文本选择，起点在行号栏是整行选择：`line_selection` 用 `usize::MAX` 表示“行尾”，向上拖时把锚点字节翻到行尾，保证正反两个方向都能覆盖整行。`三击` 或单击行号栏等同整行选择。
- 文本/列对齐/软换行三套渲染器共用同一套语义：字节偏移来自 galley 的 `cursor_from_pos`，软换行先定位段再取段内字符索引；列对齐从命中的单元格映射回整行字节。
- 选区拖到视口上下 24px 内时 `auto_scroll_drag` 通过 `ui.scroll_with_delta` 持续滚动（速度随越界距离线性增大），可一次选过整屏。
- `Ctrl+A` 选择当前视图全部可视行（`Selection` 覆盖 `0..rows-1`，末行到行尾），`Esc` 清除选区；`Ctrl+C` 交给 `App::copy_selection`（app.rs:501）：按 `bounds()` 排序后逐行切片（首行从选区字节起、末行到选区字节止），`floor_char` 规避切在多字节字符中间；无选区时复制状态栏当前选中行。
- 选区绘制为半透明 `SELECTION` 覆盖矩形，按每行/每段的文本宽度计算；整行选区铺满文本区右侧。

### 4.7 tail 跟随、轮转检测与手动重载

```
开启跟随 → 后台释放文本映射，复用行、时间、事件索引，后续从普通文件句柄按块读取
  → 文件变化通知或约 600 ms 定时检查，比较长度、修改时间、创建时间与首尾样本
  → 普通追加从最后一个完整换行后读取，重新解码未结束的行并解析时间
      → publish_append 更新文本、行偏移、时间及事件边界
      → refresh_tail 更新受影响的根视图、后代掩码与秩表
      → 顺序追加可延长合并列表，迟到、同时间冲突或旧行变化时重建受影响的合并树
  → 截断或重写从磁盘重新加载，清除失效的书签、选区和导航位置
  → F5 在后台检查全部文件
```

关闭普通文档的最后一个视图时检查其他根视图（包括合并视图）。无引用文档释放正文与索引，保留空槽以保持其他 ID 稳定。已取消的读任务退出后释放其持有的共享引用。会话快照排除空槽。

跟随中的文本通过文件句柄分块读取，避免 Windows 文件映射阻止 copytruncate。未开启跟随时，合法 UTF-8 文件仍优先使用只读映射。

### 4.8 会话持久化

```
视图结构变化 / 关闭窗口 / 点击“保存会话”
  → App::snapshot：Session::snapshot + active 标签路径
  → config::save_session → %APPDATA%/neo-log/session.json（pretty JSON）
启动
  → config::load_session → Session::restore
      → 按 id 重建文档（open_path，恢复 plugin_id/day_base）
      → 按 id 升序重建视图（解析 query、compute_rows、挂回父子关系）
      → 恢复书签（过滤越界行）、规则（重建 Matcher，保留 id/next_rule）
      → 缺失文件保留不可用占位，其他文档正常恢复
  → active 取快照中最后一个仍存在的视图路径，否则最后一个根视图
```

快照带版本号，示例文档与已释放的槽位不落盘。保存使用临时文件替换并保留备份。

### 4.9 非破坏性查找（Ctrl+F / F3）与全局搜索

查找是与过滤正交的「视图内导航」，不创建子视图、不改 `ViewNode.rows`。查询统一编译为 `SearchMatcher`（[matcher.rs](crates/core/src/matcher.rs)），渲染高亮、命中列表与全局结果上下文共用同一份语义：

```
SearchOptions { regex, case_sensitive, whole_word }
  → SearchMatcher::build(query, opts)
      → Plain { Needle, whole_word } 或 Regex { case_insensitive(!case), whole_word }
      → 全词：命中两侧不能是字母/数字/下划线
输入框 / 选项 / revision / 切换视图变化
  → ensure_find：key = (view, revision, query, options)
      → matcher.is_match 逐行扫描 visible_len(view)
      → 命中行写入 RowSet（可见行号），小集合使用有序 u32，密集区域按 4,096 行分桶，桶内选择连续区间、稀疏数组或位图
Enter / F3 → cursor 前进（越界回绕），Shift+F3 → 后退
  → selected = line_ref(row)，pending_scroll = Scroll::Row(row)
  → 渲染层用同一 matcher 给命中文本加 FIND_BG 背景 span
```

扫描 `O(N_v)` 只在 key 变化时发生；滚动帧零成本。把命中保存为可见行号使 bitmap 过滤视图下无需再反查父行。全词匹配走 `Needle::any_match`（带谓词、找到即停、无临时分配），整词搜索不会因每行构造 Vec 而变慢。非法正则在查找栏内联报错，不写入命中缓存。

全局搜索（`Ctrl+Shift+F`）复用查找选项，后台将 `find:` 和 `order:` 组成可持久化的过滤表达式。`Session::search_view` 以所选文件作为合并根，时间顺序沿用多路归并，文件顺序按原行排列，级别顺序按事件首行稳定分桶。结果复用位图、虚拟滚动、上下文、导出和子视图。时间有序的尾部追加可以增量更新，文件或级别排序的追加会重建受影响的树。双击通过 LineRef 回到原文。

**时间与 Syslog** 解析器通过 `LogPlugin::index_at` 接收前一事件时间和时区，首次加载和追加共用跨年逻辑。`raw_time_at` 返回解析时间，`time_at` 再叠加文档的纳秒校正量。时间校准只重算依赖该文档的视图。Ctrl+G 对有序视图二分查找，对乱序视图比较实际时间差。

**跟随与快照** `app/monitor.rs` 按来源文档统计新增事件，自动暂停只影响滚动。后台快照复制可见行、事件边界与时间，临时根及子树从会话中排除。快照占用与复制内容线性相关的内存，关闭标签可释放。

**模板分析** `app/patterns.rs` 用透明子视图 `templates:` 复用现有行集。后台按事件头聚合，比较当前窗口和上一等长窗口。派生匹配和排除条件共用 `log.template` 规范化逻辑，续行通过所属事件首行判断。

#### 故障分析与跨源联动

- [cases.rs](crates/app/src/app/cases.rs) 通过时间范围表达式和现有合并视图提取故障时段。模板对比复用事件模板函数。调用链在窗口内建立 ID 到事件的倒排表，以队列遍历共现 ID。对比与规则清单在后台生成，使用临时只读文档和物理行链接，跳转前验证源行内容。
- 实时规则按分组保存窗口队列。前次可见行全部保留时只处理追加部分，遇到重写、重排或过滤条件变化则按当前视图重建。静态检查以最后的可见时间戳为准，实时检查另计无新增时经过的时间。
- [linked.rs](crates/app/src/app/linked.rs) 根据录制时间关联选中日志和指定 MCAP 节点、Topic。后台读取最近两条采样和选中字段的窗口数据，反向跳转复用 Ctrl+G 最近时间定位。关闭面板释放缓存。
- [spaces.rs](crates/app/src/app/spaces.rs) 保留默认 session.json，独立工作区使用 workspaces/ws-名称.json。后台恢复成功后切换 current.txt 指针。异常规则保存在可选的 anomaly_rules 字段。
- [archive.rs](crates/core/src/source/archive.rs) 流式解压到匿名临时文件，再使用普通文本读取路径。ZIP 成员名随会话记录，成员名不参与构造磁盘解压路径。
- [report.rs](crates/app/src/app/report.rs) 使用暂存导出机制写入 HTML，文本经过转义，曲线为内嵌 SVG，不依赖外部脚本或网络。

### 4.10 F7 统计页（级别/模块/直方图/间隙）

`StatsCache`（[stats.rs](crates/app/src/stats.rs)）以 `(ViewId, revision)` 为键缓存一次完整扫描结果：

```
compute：单次遍历可见行
  → plugin.severity → 6 级计数（未知单列）
  → plugin.module   → HashMap 计数，排序取 Top 10
  → line_time > 0   → (时间, 行号) 序列
      → histogram_data：跨度/80 取「整齐」桶宽（1ms…1h），桶数上限 240
      → gap_data：相邻时间差 ≥ 1s，按长度降序取前 8
```

面板交互都转成既有能力：级别/模块点击生成 `level=…` / `module:…` 查询并 `fork_view`；直方图柱子点击生成 `time:HH:MM:SS..HH:MM:SS`（按时刻取模，见 5 节）；间隙点击回传 `Action::Jump`，直接定位到断档后的第一行。面板关闭时不计算，`revision` 变化时整表失效。

### 4.11 阅读位置、上下文与折叠

- ordinary.rs 的 ContextRows 按视图保存展开请求。沿 BitsSource 回溯并逐层用 count_before 计算插入位置，重叠行按物理来源去重。合并视图沿原始有序列表确定位置。上下文行只存在于展示层，视图位图、查询与导出保持原有语义。
- FoldCache 先识别同文件连续多行事件，再按设置分组合并相同文本或数字模板。单行隐式表示，只存可折叠区间和区间起点的可见行号。显示与跳转方向均用二分映射。WrapCache 在换行模式中用前缀和定位视觉行。两种布局均将视口换算回查询行，供分屏和时间导航使用。
- Ruler 最多使用 2048 个行号桶，分帧统计级别、书签、查找与规则标记。按视图、会话版本、查找条件和类别开关失效。关闭概览后停止扫描。
- query_bar.rs 复用核心查询解析与匹配。字段补全抽样 256 行，命中预估抽样 512 行。条件开关仅拆分简单的隐式 AND。复杂表达式继续使用原文。历史随 user.json 保存。
- Follow 将接收更新与自动滚动分开。暂停期间仍处理追加和轮转，合并视图按源文件的新增物理行统计。F11 临时只绘制主日志和主动唤起的浮层，保留原有停靠状态。

### 4.12 视图重命名与备注

每个 `ViewNode` 带可编辑的 `title` 与 `note`。`Session::set_view_meta`（session.rs:424）裁剪首尾空白后写回；名称为空时回退到 `default_view_title`（有查询用查询，否则文件名 / 合并数量 / “父标题 · 全部”）。

```
双击标签 / Alt+F2 / 标签右键「重命名 / 备注…」
  → App::open_rename(id)：载入当前标题与备注，请求输入焦点
  → rename_window：单行名称 + 多行备注（Enter 或 Ctrl+Enter 保存，Esc 取消）
  → Session::set_view_meta → ViewNode.title / note
```

修改标签标题或备注会更新会话版本以便保存，行版本保持不变，已有换行和过滤结果仍可使用。

### 4.13 列对齐视图

`LogPlugin::columns` 把一行拆成 `LineColumns { level, module, message }`，每个 `ColumnCell` 带 `text` 与可选的源字节 `range`；时间列不来自插件，而由 UI 用 `Session::line_time` 格式化（UTC，跨天视图补 `MM-DD`）。

```
ColumnsCache::ensure(view, revision)
  → 按 ≤1500 个采样行取级别/模块最大显示宽度（级别 5..9，模块 6..18 列）
  → time_range 首尾日期不同 → 时间列用 MM-DD HH:MM:SS.mmm，否则 HH:MM:SS.mmm
每行
  → plugin.columns(text) → 三格；None（续行/堆栈）整行落到消息列
  → 每格：映射装饰/规则/查找 span 到局部字节 → LayoutJob + 按列裁剪
  → 选区矩形同理按格内前缀宽度绘制；命中用 galley.cursor_from_pos 得格内字节 + range.0
```

内置插件各自负责切分：ROS 2 取 `[LEVEL] [time] [node]` 前缀，Python 取 `time - module - LEVEL - `，JSON Lines 的级别来自解析后的 `Severity::label()`、消息保留原始行，MCAP 取制表符分列后的级别、topic 和正文，声明式插件用「前缀链」启发式——只接受起点依次向前、且间隔仅有分隔符的字段，消息中的同名级别词不会误判成列。装饰区间先和单元格求交，落在格子外的 span 直接跳过，再把重叠部分换算成格子内偏移，因此 `span.end < cell.start` 不会在 `usize` 减法上溢出。columns.rs 按插件或合并视图保存列顺序、宽度、固定、显隐与消息换行配置。消息列换行按原始字节范围切片，复用 WrapCache 前缀和与单元格高亮映射。

### 4.14 单行外壳、快捷键与帮助

顶栏把菜单、工作区入口、视图树按钮、文件标签、阅读方式与跟随合并在一行。过滤标签行按需出现，窗口变窄时同级标签独立横向滚动。F11 隐藏整个顶栏，退出时恢复原来的视图路径。

| 菜单 | 内容 |
| --- | --- |
| 文件 | 打开、重载、合并勾选文件、保存会话、示例、退出 |
| 编辑 | 复制、查找/上一个/下一个、全局搜索、跳转行、切换书签、仅书签视图 |
| 显示 | 侧栏显隐、过滤栏显隐、跟随、换行、折叠重复、列对齐、分析工作台、字号缩放、顶部/底部 |
| 主题 | 深色 / 浅色 / 高对比单选，立即生效并写入 `ui.conf` |
| 视图 | 派生过滤视图、编辑过滤条件、替换当前过滤、重命名/备注、关闭子标签、关闭文件标签 |
| 高亮 | 关键词输入框与颜色选择器（菜单内编辑）、整行/文字高亮关键词、清除全部规则 |
| 帮助 | 快捷键与提示（`F1`）、关于（版本、会话文件、动态插件目录） |

菜单项统一经 `menu_item` 构造：右侧显示快捷键，不可用时 `add_enabled(false)` 置灰。动作复用过滤栏的同一组方法（`set_follow` / `set_wrap` / `set_fold` / `set_columns` / `set_stats`、`copy_to_clipboard`、`toggle_selected_bookmark`、`close_active_view`、`remove_active_level`、`zoom_font` 等），过滤栏复选框也调用这些 setter，避免菜单、复选框、快捷键多条入口出现行为分叉。

过滤栏本身也可收起：`top_bar` 只在 `filter_bar_open` 为真时挂载过滤卡片，隐藏时 `filter_input`、活动视图、过滤结果与书签都不受影响；显示菜单的“过滤栏”复选框调用 `set_filter_bar`，状态提示写入状态栏。隐藏后跟随、换行等开关仍可从显示菜单操作，窗口变窄时收起过滤栏即可消除顶部横向溢出。高亮关键词与颜色选择器随高亮菜单展开，因此顶部不再需要常驻输入行。

工作区侧栏默认用 `sidebar_drawer` 渲染 `Order::Middle` 浮层，拖动右边缘可调整宽度。用户点「固定」时才在中央日志区之前分配 `SidePanel`，收起后释放全部宽度。F9 侧栏显示文件、字段、高亮、书签。MCAP 在节点视图的中栏显示 Topic 目录，原始消息列表可从标签行直接打开。普通日志 F7 工作台中的统计页可停靠、浮动或最大化。

状态栏压缩为单行：`TopBottomPanel::bottom` 上下内边距 2px、文字 10px，右侧“文件 · 标签页 · 规则”改为普通小字而非 chip，整条约 20px。界面开关与主题一起写入 `ui.conf`（`config::UiPrefs`，键为 `theme` / `sidebar` / `stats` / `filter_bar`），启动时在构建界面之前读回；旧文件只有 `theme=` 时其余项取默认值（侧栏关闭、统计关闭、过滤栏展开）。

主题不是编译期常量：`theme::Palette` 保存手绘 UI 与日志行需要的全部颜色，`PALETTES` 中预置深色 / 浅色 / 高对比三套，`CURRENT` 只是一个 `AtomicUsize` 索引，`theme::p()` 无锁返回当前调色板。切换主题时 `apply_theme` 先 `set_theme`，再用 `apply_style` 以当前调色板重建 egui `Visuals`（浅色走 `Visuals::light()` 并同步窗口标题栏），最后丢弃 `RowCache`——它缓存了上一套调色板烘焙出的 base color、查找高亮与 galley。插件给出的级别/装饰色经 `theme::ink` 转换：浅色主题下向文字色混合，避免黄色 WARN、浅蓝 INFO 在白底上失去对比度。选择结果写入配置目录的 `ui.conf`（`theme=<id>`，同一文件还保存侧栏/统计/过滤栏开关），启动时在 `apply_style` 之前读回，因此首帧就是正确配色。

`handle_shortcuts` 集中处理 `F1` / `F2` / `F5` / `F9`、`Ctrl+S` / `O` / `W` / `Q`、`Ctrl+F2` / `Shift+F2` / `Alt+F2`、`Ctrl+C` / `F` / `G`、`Ctrl+Shift+F`、`Ctrl++` / `-` / `0`、`Home` / `End` / `PgUp` / `PgDn` 与 `Esc`。对话框打开时 `Esc` 按「重命名 → 跳转 → 全局搜索 → 帮助 → 关于 → 查找栏」的栈序关闭，之后依次清除选区、收起视图栈/派生面板与侧栏；帮助与关于是普通 `egui::Window`，不写入会话快照。

### 4.15 日志行右键菜单

三种行渲染路径（普通/折叠、软换行、列对齐）都调用同一个 `row_context_menu`：右键时把指针下的单词按 widget id 存入 egui 临时数据，菜单在后续帧继续读取它，避免菜单打开后指针移入菜单项时丢失上下文。菜单只把用户意图写进 `log_view::Response.action`，由 app 的 `handle_row_action` 执行，视图层不接触剪贴板、过滤视图或高亮规则：

| 菜单项 | 执行 |
| --- | --- |
| 复制整行 / 复制选中内容 / 复制单词 | `ctx.copy_text`，选区按 `Selection::row_range` 截取并 floor 到字符边界 |
| 添加 / 移除书签 | `session.toggle_bookmark`，与 `Ctrl+F2`、行号圆点同一入口 |
| 高亮单词（文字）/ 以该词高亮整行 | 新增文档级高亮规则，颜色取高亮菜单中的选择器 |
| 筛选包含该词 | 把词转成 `re:<escaped>` 后派生子视图；`literal_query` 转义正则元字符，避免 `level=warn`、`a.b` 被重新解释成级别过滤或正则 |
| 只显示 X 级 | `level=warn` 等精确级别查询；级别来自插件解析 |
| 只显示模块 X | `module:<name>`，含空格时给模块名加引号 |
| 在全部文件中搜索该词 | 填入查找框并打开全局搜索窗口 |
| 展开 / 收起这 N 行 | 折叠模式下调用 `fold_cache.toggle`，组号与折叠徽标一致 |

### 4.16 MCAP

LogDoc 在文本编码处理前检查 MCAP 魔数。会话中的编码设置不会覆盖二进制识别。loader.rs 在后台串行读取用户选择的 .mcap 批次，按记录检查取消标记。完成后主线程通过 Session::attach_document 分配文档 ID。启动时若快照包含 MCAP，后台恢复整个会话，完成前不自动保存。

McapBag 使用带缓冲的只读文件句柄，内存字节入口保留全量解析路径。磁盘打开顺序如下。

1. `mcap/index.rs` 按规范化路径定位用户缓存中的 `.mci`。文件长度、修改时间、可用的创建时间和最多九个 4 KiB 样本（包括首尾）共同组成指纹。读取后再次检查指纹。保留时间戳且避开采样点的原地改写仍可能漏检，需要删除对应缓存后重开。
2. 命中时恢复 Schema、Channel、Chunk 定位、Topic 与节点摘要、各消息的时间、级别、数值和物理位置。字典以 JSON 编码，消息按每 4096 行一组以小端二进制编码。各块单独 Zstd 压缩和 CRC32 校验，解码时验证引用与边界，再重建按 Topic 和录制时间排列的行号。解码语义或存储格式变动时须升级 `FORMAT`。
3. 未命中时 `mcap/native.rs` 从 Footer 定位 Summary，校验非零 Summary CRC，读取 Chunk Index 并核对紧随 Chunk 的各通道 Message Index。详见 [MCAP 规范](https://mcap.dev/spec)。符合条件的二进制通道按块内偏移排序，记录 `Loc::Indexed`，普通时间查询、计数和频率统计直接读取录制时间。访问消息正文、原始载荷或发布时间时才解压，并核对消息头、通道和时间。健康摘要单独显示索引状态与累计解压次数，索引完成时可能仍有未校验的载荷。
4. 含日志、图像、JSON 或未知编码的块以及不能验证原生索引的块会逐条解析。Summary 或单块 Message Index 超过 32 MiB 时回退到顺序解析。若延迟索引后的消息总数与 Statistics 不符，丢弃本次结果重新全量解析。仅在索引无已知错误且文件指纹未变时替换缓存，写入取消、目录不可写或字典过大均不会覆盖旧索引。跟随追加只更新内存，下次打开按新的指纹重建。

无压缩块的消息直接记录文件偏移。跟随从未消费的记录头继续，坏块报错并跳过，未写完的尾记录等待下次追加。单条已知记录和 Chunk 的解压长度均限制为 512 MiB。非零 Chunk CRC 在解压后验证。

每个录包用 LRU 保留最多 64 个解压块、合计最多 128 MiB，超预算单块用完释放。行缓存按写入顺序淘汰，限制为 8 MiB 文本或 32,768 行。LineText 对纯文本借用原文，对 MCAP 持有 `Arc<str>`，缓存淘汰时已有引用仍然有效。状态栏级别、统计窗口的级别与模块均从消息索引读取。

显示时每条消息格式化成一行，字段用制表符分开：

```
MCAP <log_ns> <LEVEL> <topic> <schema> <log?> <node> <publish_ns> <stamp_ns> <k:v;...> <body>
```

`log?` 为 `1` 的是日志型通道：schema 像 `*/Log` 或 `foxglove.Log`，以及 JSON 里同时有级别和 `msg` / `message`。图像能从 CDR 头读出宽高时正文写 `宽x高 字节数`，其余二进制正文是 `binary NB`。正文截断到 4KB；标量字段在截断前写入 `k:v` 段，供 `field:` 和属性统计使用。物理行号按文件记录顺序分配。若录制时间乱序，日志和归并通过 log_time 排序的引用访问原始记录。同一 Topic 的属性历史按 header.stamp 排序，缺失时回退到 log_time。旧会话中的 MCAP 书签按原来的时间排序转换为物理行号。

`McapCatalog` 挂在 `LogDoc.mcap` 上，不写入会话快照。里面是 topic（条数、起止时间、频率、属性的当前值 / 最小 / 最大 / 变化次数）和发布者节点（来自 JSON 的 `name` / `node`，CDR Log 的 name，或 Channel metadata 的 `callerid`）。侧栏用它画两棵树。

打开后 `create_doc_view` 再派生 `field:log=1`，标题为「日志」。没有记住叶子时，标签默认回到文件根视图。Topic 和节点消息列表、显式右侧对照及旧会话投影沿用 Session::open_mcap_history。

| 按钮 | 子视图查询 | 行内容 |
| --- | --- | --- |
| topic「历史」 | `field:topic=<path> field:series=-` | 该 topic 的原始消息 |
| 节点「历史」 | `field:node=<name> field:series=-` | 该发布者的原始消息 |
| 属性右侧对照或旧投影 | `field:series=<topic>#<field>` | 值变化才新增一行，正文带 `×次数` |
| 旧会话原始投影 | `field:series=<topic>#<field>#raw` | 逐条取值，最多 10000 行 |

同一查询已经存在时直接返回那个子视图。旧属性投影使用临时文档，视图挂在原文件的标签下，不写回消息索引，所以行号和书签不动。点按 `header.stamp` 对齐。重载和会话恢复走 `rebuild_mcap_series`，用视图查询把这些投影重建出来。topic、级别、时间和 `field:key>40` 直接查索引；正则和全文搜索才格式化文本。高频通道（约 20 Hz 以上，以及名字里带 `/tf`、`imu`）在树上先显示频率和间隙，不自动展开。右键有时间的行打开时间关联设置，默认半径 50 ms。

#### 根视图的节点快照

`app/src/mcap_snapshot` 按 DocId 保存选择，按 McapBag 的 generation 丢弃旧索引、快照、筛选结果和曲线。根视图默认使用此面板，切到「消息」、派生子视图或分屏时复用原日志列表。F11 保留三栏内的选择。书签和导航使用物理行号，面板内部使用所选时钟排序后的行号。

- `Index` 按 (选定时钟, 物理行号) 记录消息，另存每个 (节点, Topic) 的行号序列。对齐在这些序列上二分，避免混用以 header.stamp 为主的旧 Topic 顺序。选中时间、节点、对齐方式或阈值变化才重建快照。
- `mcap/attributes.rs` 从原始消息读取 JSON 叶子，保留类型和数组下标。右键生成 Topic 条件与 `mcap.attr:` 精确谓词，直接在录包记录上匹配，不依赖预览字符串。
- `Job` 后台构造索引、当前快照和选中属性的完整历史。更换请求取消旧任务。时间轴、树和表按可见行绘制，内嵌历史复用 `chart.rs`，图表点击回传时间轴行号。该路径不创建历史临时文档。

- `desk.rs` 在后台按流对齐，搜索流式遍历 CDR 属性，监视按流批量投影最近 16 个样本。浮窗关闭时释放查询缓存。监视方案随文件面板序列化。异常定位读取完整主曲线、变化和缺失索引，不使用绘制时的抽样结果。 Watch 列表是监视和表头置顶的共同来源。恢复时按节点、Topic、路径合并旧 pinned 数据，已有监视项的别名和顺序优先。
- 录制时间复用原索引。切换其他时钟时 `synchronized_times` 构建物理行到时间的映射。自定义消息头时钟依赖消息定义版本。变更时重建索引，通过物理行恢复选中消息。
- `filter/attribute.rs` 解析带类型的属性条件。扫描时仅在需要相邻比较时按文档、时钟构建上一条消息的物理行号表，使用完整节点和 Topic 流，扫描结束后释放。

#### 快照对比、监测与状态恢复

- A/B 锚点保存物理行和录制时间。对比请求分别对齐 A、B，在两个端点的属性并集上计算差异。JSON null 与缺少字段分别用 Some(Null) 和 None 表示。固定属性按节点、Topic 和路径寻址，参与其他节点的快照。
- 曲线按消息流分组，同流叠加只解码一次。独立的后台规则扫描也按流分组，汇总级别、全局间隔与所有阈值越界行。导航条按像素合并书签和告警，用二分查找定位到最近录制时间。 Topic 属性、消息详情和节点属性通过同一份面板历史展示曲线、表格和逐属性统计。表格按完整流分页。详情带上物理行号，避免同一 Topic 多个发布者串线。时钟与选区一起传给 open_time_range。
- 历史表格按可见窗口分块读取原始记录，避免从浮点绘图坐标反推原始值。CSV 流式写入并复用 export::Staged 的临时文件、取消和原文件保护逻辑。主属性或录包版本变化会使旧读取任务失效。
- 会话的 mcap_panels 按文件路径保存界面选择，缺少该成员的旧会话仍可加载。只在对应录包就绪后恢复，曲线缓存和原始消息不进入会话文件。已关闭根标签的缓存随结构更新释放。

#### 可视化与消息编码

- `ui/visual.rs` 为四个浮窗分别保存来源，借助当前 `Index` 对齐采样，始终按物理行取载荷。轨迹按同一条消息投影两个数值字段，抽样显示保留分段和极值，游标未被抽中时另外读取对应点。姿态工具按 x、y、z、w 顺序归一化四元数。
- `ui/sensors` 单独读取标准 ROS 2 传感器的 CDR 布局，检查行跨度、字段偏移、大小端和数据长度。图像与点云各缓存一个预览，切换样本取消旧任务。点云采用正交投影和深度排序。
- `ros2/idl.rs` 将消息结构声明转换为字段定义，复用原有依赖编译与版本管理。`ros2/xcdr.rs` 按 [DDS-XTypes 1.3 第 7.4.3 节](https://www.omg.org/spec/DDS-XTypes/1.3/PDF) 处理 CDR2，最大对齐为 4 字节。完整读取、字段投影、跳读、校验和复制结构均经过分隔符边界检查，跳过未知可选成员，遇到未知必需成员报错。CDR1 的定长偏移缓存不用于 CDR2。

#### ROS 2 节点快照与历史

- `mcap.rs` 读取 ros2msg、ros2idl 和 idl Schema 正文并保留 Channel ID。持久化索引 `NEOMCI03` 保存内嵌定义，旧索引首次打开时自动重建。自定义定义单独写入配置目录，用户修改无需重建时间索引。
- `mcap/ros2.rs` 按通道延迟编译 CDR1 / CDR2 解码计划。根类型先检查文件路径和 Channel 或类型绑定，自动模式依次查找手动覆盖、可编译的内嵌定义和目录类型。依赖优先从随定义提供的 MSG 段解析，其余依赖通过本地类型库、录包补充定义和内置常用结构解析。对齐从四字节封装头结束处开始计算。数组、递归、字符串、字段和解码工作量均设上限。
- `app/definitions.rs` 在后台对真实样本试解，写入成功后再发布新定义。定义版本独立于录包代次，节点快照、历史、阈值、详情和日志联动随版本刷新。节点视图按节点和 Topic 提取属性，历史、表格和 CSV 共用选定路径读取，大型基本类型数组可以直接定位所需下标。
- 通用 CDR 解码发生在属性访问时。消息列表摘要、分析工作台和时间索引仍沿用原有采集逻辑，新增的自定义字段不会扩充常驻数值索引。

#### MCAP 节点缓存与版本

- `ros2/layout.rs` 编译固定布局的八种对齐余数。线程缓存最近使用的字段投影，通过弱引用区分消息计划。变长字段按 CDR 长度跳读，诊断另走全字段校验，避免只读曲线时创建无关值。文件读取复用顺序缓冲，内存载荷直接借用切片。
- `ros2/versions.rs` 用根类型和传递依赖的有序字段生成布局标识，冲突比较使用完整字段列表。绑定与手动定义一起持久化。按需诊断后台遍历 CDR 通道，按录包代次和定义代次丢弃过期任务。
- `mcap_snapshot/memo.rs` 在每份活动时间索引内保存估算字节上限的 LRU，消息和快照分别 96、32 MiB，历史 256 MiB。只缓存没有固定项与阈值的完整快照，其他快照仍可复用消息。键包含定义代次和分页信息。正在构造、引用中的结果、基础索引及 Chunk 缓存另计。
- `model/history.rs` 使用连续数值数组复用流的行号和录制时刻，以缺失标记分段。每 128 个点打底，再每 16 组合并。桶保留首尾、极值位置、和与数量。完整图和局部图都保留尖峰，放大时读取缓存的原始值。历史表和 CSV 从载荷读取精确值。取消的任务不加入缓存。

#### ROS 2 消息目录

- `app/definitions/scan.rs` 在后台按根目录优先级迭代遍历，使用 xml-rs 提取 package.xml 的 package/name。先收集规范化类型和来源，再复用 CDR 编译器校验跨包依赖、递归深度、未知类型和循环引用。单个错误以类型和路径列出，其他独立类型可继续使用。
- `app/definitions/directories.rs` 保存根目录列表，使用独立的 notify 递归监听合并约 250 ms 内的文件事件。常规每 30 秒检查一次目录，监听注册失败时每 3 秒重试。任务串行发布，根目录配置或手动定义变化时忽略旧任务的结果。缓存记录文件路径、长度、修改时间和定义正文，命中时跳过正文读取。收到消息文件事件时会主动重读对应路径，手动重新扫描绕过全部缓存。
- `Definitions.directory` 是共享的只读映射，不写入手动覆盖文件。有效类型集合改变后刷新已打开录包的定义版本，新录包自动使用当前映射。试解中的旧任务失效，编辑中的草稿保留，快照和历史重算时复用时间索引。

### 4.17 MCAP 一档工作台能力

- **健康摘要**：`McapBag::health()` 只把 Message 计入消息数、Topic/节点集合与首尾时间，Attachment 和 Metadata 单独计数；Chunk 压缩按压缩字段聚合。`complete` 表示 `consumed == bytes.len()`，UI 同时检查 `catalog.error`，因此「完整」是索引是否走到包尾且没有解析错误，不包含逐条 record CRC 校验。
- **树形浏览** 位于 `app/src/mcap_tree.rs`。每个 MCAP 面板在中栏切换节点、Topic、收藏、最近四个标签，F9 仍是通用工作区。按文档缓存树结构和检索词，只在 `McapBag::generation()` 或排序方式改变时重建。搜索、折叠和收藏变更只更新可见行索引。搜索独立记录临时折叠状态，清空时恢复原有层级。`ScrollArea::show_rows` 只绘制视口附近的固定高度行。收藏项保存在 `user.json`，最近访问及多选状态按文档保留在内存中。 按需解析的 CDR 属性可作为动态项进入收藏或最近列表，无需写入数值索引。
- **初始视图与导航** 首次选择录包时优先打开非空日志页，附件和元数据单独存在时仍显示全部消息。`app/src/navigation.rs` 维护最多 128 步前进后退记录，关闭视图和源文件重写时剔除失效位置。`session.json` 的可选字段 `positions` 和 `leaves` 保存滚动位置、顶部时间、选中消息与各根视图上次使用的子视图。曲线跳转历史仅保存在本次运行中，记录时钟、字段、缩放、光标和框选范围，复用已有图表数据。
- **Topic 显示预设**：`topics_query()` 把多个 Topic 转成 `field:topic=...` 的 OR 查询，带空格的 term 整体加引号；`NeoLogApp::open_mcap_topics()` 在文档根视图下调用 `Session::fork_view`。预设独立于普通查询预设，写入 `user.json` 的 `topic_presets`，旧文件通过 `serde(default)` 兼容；每个文档的勾选状态只在运行时按 `DocId` 保存。
- **按需载荷读取**：`raw_payload()` 对 Message 跳过 22 字节记录头，对 Attachment 解析名字、媒体类型与内容，对 Metadata 返回完整原始记录；Chunk 内消息先取对应解压结果。`McapPayloadKind` 让 UI 只对可读取载荷显示右键入口。Metadata 的文本预览复用 `Session::line_text()` 的可读摘要，Hex 与另存仍使用原始记录。
- **预览与另存边界**：`payload.rs` 负责 JSON 美化、UTF-8 lossy 解码、按字符截断和 Hex dump；文本最多 200000 字符，Hex 最多 64 KiB。预览不修改载荷，另存始终写完整字节。`export.rs::safe_payload_name()` 剥离目录、控制字符与 Windows 非法字符，并处理保留设备名，附件名不能借此穿越保存目录。
- **当前视图导出**：`export_active()` 只遍历活动视图的可见行。文本报告保留标题、查询、书签与规则；`export::stream()` 在后台分行写入 BufWriter，每 512 行检查取消并上报进度。只有界面收到成功结果才重命名临时文件。取消时丢弃临时文件。CSV 转义逗号、引号与换行，并对前导空白后的 `=`、`+`、`-`、`@` 公式前缀加单引号，普通可解析数字不变；JSON Lines 每行一个完整对象。新增 `payload.rs` 与 `export.rs` 都是 app 内可独立测试的纯逻辑模块，不进入 core 依赖。

### 4.18 MCAP 二档分析工作台

- **分屏** 右侧持有独立的 `ViewId` 与滚动、选择和绘制缓存。两侧根据实际可见行同步。共享祖先的过滤视图通过位图 select 回溯和 count_before 下推，时间重复或缺失时仍能定位原始行。文件和独立投影之间按时间定位。
- **时间导航** `timeline.rs` 按视图和会话版本分帧计算时间范围与 1024 个统计桶，已排序数据缩放时二分确定扫描区间。导航选区调用 `Session::derive_range`，只复用指定父视图的直接子标签。关联对话框的闭区间会将右端增加 1 ns 转为查询使用的半开区间。全部文件范围取自当前打开的根视图，排除失效和临时文档。
- **详情与差异** `details.rs` 仅缓存当前记录和基准记录，按物理行与录包代次校验。通过 `payload_prefix` 限制载荷复制，上一条消息通过 Topic 索引查找。对比使用两侧字段路径的并集。完整导出继续走 `raw_payload`。
- **工作台布局** 三种布局共用一份分析状态，停靠面板在日志中心区之前分配，最大化使用临时浮层。按需打开的面板收起后释放布局空间。偏好写入 `ui.conf`，不改变会话文件格式。无窗口测试用双 Topic 录包覆盖四个分析页、详情切换与固定、关联边界和时间条事件。
- **纯分析层与物理行锚点**：`core/src/mcap_analysis.rs` 直接读取 `McapBag` 的时间戳、Topic 与数值字段索引，不格式化消息正文。`McapPoint`、`McapTimingPoint`、`McapClockPoint`、`McapEvent`、`McapAnomaly` 都保留 `line`，UI 的跳转最终仍落到 `LineRef { doc, line }`。数值字段 ID 在每条曲线开始时解析一次，避免逐行重复查找字段名；非有限数值不进入曲线。
- **统一时钟语义**：`McapClock` 支持 HeaderStamp / LogTime / PublishTime。HeaderStamp 与 PublishTime 缺失时回退到 LogTime。偏差页分别计算 `log_time - header.stamp` 与 `log_time - publish_time`，展示 P50/P95/P99、最大绝对偏差和负值数量；前者是数据产生到记录延迟，后者更接近发布到记录延迟，不能直接解释为网络延迟。
- **曲线组件与联动**：`app/src/chart.rs` 是自绘 egui 组件，不引入图表依赖。多条属性曲线可用「独立刻度」分别映射到 0..1；原始阈值在归一化模式下按每条曲线自身的可见值域换算，共享值轴模式则按全局可见值域换算。共享 `Arc<Vec<PlotSeries>>` 数据只在数据对象变化时重建时间索引，稳定帧复用可见范围的 min/max 降采样结果；HeaderStamp 等可能让原始点序非时间有序的情况由索引兜住，最近光标也按时间二分查找。滚轮围绕指针缩放，拖拽平移并限制在数据时间范围，`Shift+拖拽` 框选，单击返回 `PlotAction::Jump(line)`。日志同步使用固定光标，与临时 hover 光标分离。框选结果由 `Session::open_time_range()` 在单个 MCAP 文档根视图下派生半开绝对时间区间，即使存在合并根也不会污染分析时间范围；查询携带选中的 MCAP 时钟并保留到纳秒，避免窄窗口被毫秒格式折叠。
- **频率、关联与异常**：`topic_timing()` 按相邻消息间隔计算实际 Hz、P50/P95/P99、最大间隙，以及超过 `P50 × late_factor` 的最长连续迟到段。`events()` 按当前选中的 MCAP 时钟把固定 Topic 列表映射为共享时间轴上的通道索引，点击中心事件后按 `±window_ns` 高亮其他通道；中心同时保存数组下标与物理行，Topic 列表、时钟或非破坏性数据重建后按物理行重新定位。绘制仅处理可见事件并按 Topic lane 和像素桶降采样，但始终保留可见中心事件；点击命中同时限制车道与垂直距离，同位置时优先中心事件，避免重叠事件跳错 Topic。`detect_anomalies()` 覆盖越界、变化率尖峰、长消息间隙、字段连续不变和周期跳变，结果按时间、物理行和种类稳定排序。
- **缓存与生命周期**：`app/src/mcap_analysis.rs` 持有当前 MCAP 文档和 `Dataset`。文档和录包代次决定数据集是否更新。频率、关联、时间偏差及规则异常分别维护计算结果。异常页只为规则计算保留选中字段的数值序列。属性历史的缓存、图表范围及游标归节点视图管理。
- **能力边界**：分析仅使用 MCAP 索引已识别的 Topic 与数值字段。未知 ROS 消息、protobuf 或图像/点云载荷不会为分析额外常驻解码；阈值与规则是用户配置的诊断条件，不代表 MCAP 数据本身的有效性校验。

## 5. 过滤 DSL

`parse_query`（filter.rs:81）按空白切词，双引号保留空格，非法引号/正则返回中文错误并显示在状态栏。所有词项 AND。

| 语法 | 含义 |
| --- | --- |
| `timeout reset` | 同时包含两个子串（ASCII 大小写不敏感） |
| `"connection reset"` | 含空格的短语 |
| `!error` | 取反 |
| `re:time.?out` | 正则（始终大小写不敏感） |
| `module:planner` | 插件解析出的模块名包含该子串 |
| `level>=warn` | 级别至少 WARN（`>` 为严格高于，`<=`/`<` 同理） |
| `field:key=value` | 结构化字段精确相等；`~=` 为子串。`field:key>40` 以及 `>=`、`<=`、`<` 做数值比较 |
| `time:08:00:00..09:00:00` | 时刻区间 `[起, 止)`。起点晚于终点时跨午夜。任一侧带日期时按绝对时间 |
| `"mcap-time:header:2026-01-01 00:00:00..2026-01-01 00:00:01"` | MCAP 专用纳秒精度绝对时间范围；时钟可选 `header` / `log` / `publish`，普通 `time:` 在 MCAP 中仍使用 `log_time` |
| `bm:` / `bookmark` | 仅书签行，书签变化后重算 |

## 6. 插件契约

```rust
pub trait LogPlugin: Send + Sync {
    fn id(&self) -> &str;
    fn name(&self) -> &str;
    fn sniff(&self, path: &Path, sample: &[&str]) -> f32 { 0.0 }
    fn timestamp(&self, line: &str, day_base: i64) -> Option<i64>;
    fn severity(&self, line: &str) -> Option<Severity>;
    fn module<'a>(&self, line: &'a str) -> Option<&'a str>;
    fn columns<'a>(&self, line: &'a str) -> Option<LineColumns<'a>> { None }
    fn field(&self, line: &str, key: &str) -> Option<String> { /* logfmt 默认实现 */ }
    fn decorate(&self, line: &str, out: &mut Vec<StyledSpan>);
    fn row_style(&self, line: &str) -> RowStyle;
}
```

`id`/`name` 返回 `&str` 而非 `&'static str`，因为声明式插件在运行时持有 `String`。

- 自动探测：`PluginRegistry::detect` 取 `sniff > 0` 中的最高分，全部为 0 时回退 `PlainPlugin`。
- 时间戳必须由插件给出；默认实现调用通用解析器（ISO、方括号、纯时间、Python logging 等）。
- `field` 用于 `field:key=value` 过滤：默认实现按 logfmt 解析（引号内可含空格、key 大小写不敏感、值去引号与尾部标点）；结构化插件可覆盖，JSON Lines 默认支持 `a.b` 嵌套路径。
- `decorate` 输出字节区间样式，渲染层负责与高亮规则叠加。
- `columns` 供列对齐视图使用，默认 `None`（整行按普通文本渲染）；返回 `ColumnCell` 时可携带源行字节区间，使选区、装饰与查找仍以原始字节为准。
- `field_contains` 与 `field` 语义一致但无字符串分配，供 `field:` 过滤逐行调用；覆盖了 `field` 的插件必须同时覆盖它（JSON Lines 已覆盖）。
- `detect_severity` / `decorate_severity` 用字节 token 扫描实现原 `\b` 语义，不再逐行跑正则；ROS 2 插件的 `[级别] [秒.纳秒] [模块]` 前缀由一次手动解析同时供 sniff / 时间戳 / 级别 / 模块 / 列视图 / 装饰使用。
- 用户可在侧栏为单个文档改选插件，后台重建该文档及其相关视图。
- 内置插件位于 [crates/plugins/src](crates/plugins/src)：MCAP（制表符行，`topic` / `node` / `series` / 标量字段）、ROS 2（`[INFO] [sec.nanos] [node]`）、Python logging（`asctime - name - LEVEL - msg`）、JSON Lines（`timestamp`/`level`/`module` 等字段，epoch 自动换算秒/毫秒/微秒/纳秒）、通用文本。`McapPlugin` 的 sniff 分数是 0.99，高于 ROS 2 的 0.95，只匹配 `MCAP\t` 开头的行。

### 6.1 声明式 JSON 插件

`DeclarativePlugin`（[declarative.rs:12](crates/plugins/src/declarative.rs#L12)）把同一套 trait 能力数据化：

| JSON 字段 | 映射到 trait |
| --- | --- |
| `sniff` / `sniff_score` | `sniff`：任一样例行含子串即返回得分 |
| `timestamp` | `timestamp`：`common` 交给通用解析器；`epoch` 用 `sec_group`+`nanos_group` |
| `severity` / `module` | 各自一个正则 + 捕获组 |
| `decorate` | 正则命中文本的 `fg`/`bg`/`bold` |
| `severity_styles` | 按级别覆盖 `row_style` |

`columns` 由同一组正则派生：按匹配起点排序后逐段接受，只有两段之间全是分隔符（空白、`:-|;,[]()`）才把字段放进对应列，遇到消息正文立即停止，因此消息里恰好出现的级别词不会变成一列。

`load_dir`（declarative.rs:322）在启动时读取配置目录 `plugins/*.json`，按文件名排序；单个文件失败只记录到 `LoadReport.errors`，不影响其他插件与启动。JSON 示例见 [examples/plugins/service-log.json](examples/plugins/service-log.json)。不做任意代码执行的取舍见第 8 节。

新增 Rust 插件三件事：实现 trait → 加入 `builtin_plugins()` → 写 `sniff` 与至少一个时间格式测试。新增日志格式也可以完全不写 Rust，直接放 JSON。

## 7. 复杂度与性能

| 操作 | 复杂度 | 说明 |
| --- | --- | --- |
| 打开文件 | `O(n)` | 建行索引 + 逐行时间解析；mmap 无整文件拷贝，行索引用 `memchr` 扫换行 |
| 逐行级别 / 模块解析 | `O(行长)` | 字节 token 扫描，无正则、无分配；ROS 前缀一次解析供多个查询复用 |
| 时间戳解析 | `O(行长)` | 数字扫描快速路径（含小数位），非标准空白/格式回落正则 |
| 大小写不敏感匹配 | `O(行长)` | ASCII 查询用 `memchr2` 定位首字节，再比较剩余字节 |
| 正则过滤 / 正则查找 | `O(N)` | 从 HIR 提取“必须出现”的字面量先做 `memchr` 预筛，仅候选行进入正则引擎；交替与可选段不预筛 |
| 取一行普通文本 | O(1) 定位 | 偏移数组直接切片，另计行尾清理 |
| 合并 k 个文件 | `O(N log k)` | 堆大小 k；输出 N 个 `LineRef` |
| 过滤一层 | 顺序扫描父结果及掩码，另计事件和上下文展开 | N 为根行数，密集结果约 N/8 + N/16 字节，稀疏结果按命中行号存储 |
| 位图取第 k 行 | 密集结果 O(log(N/64))，全命中或稀疏结果 O(1) | 不随视图深度增加 |
| 重算子树 | `O(Σ N_i)` | 自顶向下；未变化的父行不重新匹配 |
| 每帧渲染 | `O(可视行)` | `show_rows` 只构建约 50 行；样式/装饰/查找 span 与 galley 命中 `RowCache`，首帧后才解析 |
| 查找扫描 | `O(N_v)` | 仅 `(视图, rows_rev, 查询, 选项)` 变化时；滚动与导航为 `O(1)` |
| 全局搜索 | `O(N_全部)` | 所选文档扫描和位图，时间合并另需多路归并 |
| 折叠分组 | `O(N_v)` | 仅 `(视图, rows_rev)` 变化时；滚动为 `O(可视条目)` |
| 列宽采样 | `O(min(N_v, 1500))` | 仅 `(视图, rows_rev)` 变化时；滚动为 `O(可视行 × 4 格)` |
| 统计计算 | `O(N_v)` | 仅在面板打开且 key 变化时；直方图桶数 ≤ 240 |
| MCAP 分析重算 | `O(Σ 字段消息数 + 诊断 Topic 消息数)` | 仅在 MCAP 数据代次或对应页面的字段、Topic、时钟、规则 key 变化时 |
| MCAP 曲线绘制 | 数据变化 `O(Σ 曲线点数)`，视图变化 `O(可见点数 + 像素桶数)` | 稳定帧复用降采样结果；hover/点击按时间索引二分，不逐帧线性扫描 |
| 换行布局重建 | `O(N)` | 仅在 `(视图, revision, 列宽)` 变化时；滚动为 `O(可视段)` |
| tail 检查 | `O(文档数)` | 每 600ms 一次 `metadata` + 每文件 ≤4 KB 前缀读取；有变化才 `O(n)` 重载 |
| 手动重载 | `O(Σ N)` | 强制重读全部磁盘文件；书签按 Append/Rewrite 保留或清空 |

内存对比：100 万候选行过滤后，`Vec<LineRef>` 约 8 MB；位图约 124 KB + 秩表约 62 KB。代价是随机取行多一次 `select`。

百万行 ROS 2 基准（`cargo run --release --example perf -p neolog-plugins`，Windows 本机；数值随机器浮动）：

| 操作 | 优化前 | 优化后 |
| --- | --- | --- |
| 打开 1M 行（建索引 + 时间轴） | 237 ms | 85 ms |
| 过滤 `level>=warn` | 174 ms | 53 ms |
| 过滤 `level=error` | 182 ms | 51 ms |
| 过滤 `module:lidar` | 178 ms | 61 ms |
| 过滤 `timeout`（纯文本） | 82 ms | 26 ms |
| 过滤 `re:latency 49[0-9]ms`（需加引号作为单个词项） | — | 37 ms |
| 正则扫描 1M 行（同一表达式，含取行） | 56 ms | 27 ms |
| 查找扫描 1M 行（纯文本） | 85 ms | 44 ms |
| 查找扫描 1M 行（正则） | — | 40 ms |
| 50 个可视行的逐行解析 | 44 µs | 21 µs |
| 50 个可视行的样式 + span + LayoutJob 构建（每帧，临时进程内基准） | 40 µs | <1 µs |
| 统计窗口全量扫描 | — | 121 ms |
| `field:level=INFO` 全量扫描（行内无 `=`） | 156 ms | 13 ms |
| `field:level=INFO` 全量扫描（logfmt 行，80 万命中） | — | 65 ms |
| `field:frame=999999` 全量扫描（logfmt 行，1 命中） | — | 71 ms |

优化手段：级别关键字改为字节 token 扫描（保留 `\b` 语义）；ROS 2 前缀由多次正则捕获改为一次手写解析；时间戳增加纯数字快路径并保留正则兜底；ASCII 大小写不敏感查找用 `memchr2` 找首字节；正则过滤与正则查找先用 `regex-syntax` HIR 提取“必须出现”的字面量做预筛（交替与可选段放弃预筛，非 ASCII 行直接交给引擎，避免破坏 Unicode 大小写折叠语义）；`plugin_for` / `rules_for` 改为借用返回、`field:` 走 `field_contains`、书签仅在过滤器需要时查询，去掉每行的临时字符串、`Arc` 克隆与哈希查找；行索引用 `memchr_iter` 扫换行；渲染层用 `RowCache` 缓存每行的样式、span 与 galley，滚动帧不再重复装饰与排版；`field:key=value` 先用 `memchr` 找 `=`（没有 `=` 的行直接判否），纯 ASCII 且无引号的行只在 `=` 之间跳跃并取名字/值，引号或非 ASCII 行回退到原分词器，并在分词前用 ASCII 大小写不敏感查找确认 key 出现。大视图的统计计算已移入后台。

普通文本跟随、深层过滤、关闭文档与状态栏的最新测量见 [普通日志性能对比](PERFORMANCE.md)。

## 8. 设计取舍

1. **不可变视图树 vs 可变管线**：子视图引用父结果，天然支持多层过滤与一致的书签；代价是父视图更新需重算整棵子树（当前规模可接受）。
2. **过滤结果存储** 子视图与根共享坐标，付出密集位图按根行数分配的空间。低命中率结果转为稀疏行号。
3. **物理行键 vs 视图行号**：书签、选中、规则都锚定 `(DocId, line)`，切换标签/过滤后仍然有效。
4. **egui vs Web 前端**：无 Node 依赖、单可执行文件、虚拟化简单；文本排版能力有限，软换行采用等宽列估算而非完整字形测量以保持百万行可滚动。
5. **插件在进程内 vs 动态库**：进程内零序列化开销、可直接返回借用切片；动态加载选择 JSON 声明式而非 dylib，因为 Rust 无稳定 ABI、且不希望在日志分析器里执行第三方代码。表达力不足的部分仍可编译内置插件。
6. **跟随检测** 文件通知配合定时轮询。若长度、时间和首尾样本均未变化，中间的原地改写仍可能漏检。
7. **会话恢复** 缺文件保留路径和占位，其他文件与视图可以继续使用。
8. **查找与折叠是渲染层能力**：命中行与折叠组都不修改视图树，因此不改变书签/规则锚点，也不产生多余标签；代价是查找/折叠缓存需要监听 `rows_rev` 并重建，且折叠只合并相邻同模板行。
9. **`time:` 默认按时刻**：直方图点击与不带日期的 `time:` 过滤共用「一天中的时刻」，起点晚于终点表示跨午夜；带日期的区间按绝对时间匹配。
10. **全局搜索** 从所选物理文档创建独立结果树，按时间、文件或级别排序，支持跟随和全量导出。
11. **列视图由插件切分而非固定正则**：每种格式的前缀规则本就写在插件里，列视图复用同一份解析，避免 UI 与插件对“模块从哪开始”给出两种答案；代价是无前缀的续行只能落在消息列，声明式插件对字段顺序有要求。
12. **MCAP 用 Chunk 索引接进现有视图树**：过滤、书签、合并和子标签仍是同一套视图。索引记下时间和偏移，行文本按需格式化，属性历史不写回原文档，跟随只解析新增记录。健康摘要、Topic 组合预设、载荷检查与当前视图导出都复用这条路径；预览截断而不改写载荷，另保全量。节点视图另行按需读取 ROS 2 消息定义，未知载荷只留摘要。

## 9. 验证

- `cargo test --workspace`：覆盖 MCAP 解码 / lz4 Chunk / 坏尾保留 / 属性历史折叠与子视图复用、健康摘要、Topic 组合查询、Topic 检索排序、Message/Attachment 原始载荷读取、Topic 预设旧配置兼容、文本/Hex 预览截断、CSV 引号/换行/公式转义、JSON Lines 与安全载荷文件名；二档分析覆盖时钟选择与物理行保留、频率百分位与连续迟到、两种延迟偏差、事件排序与关联窗口、五类异常、纳秒时间区间派生及复用；关联回归覆盖时钟切换丢弃旧框选、重写清除失效锚点、中心事件跨重建定位与像素降采样后的中心点击优先级；图表覆盖像素桶 min/max 降采样与尖峰保留、极值时间映射、共享/归一化值轴、滚轮缩放、拖拽平移、Shift 框选、单击跳日志行、共享数据稳定帧缓存、非时间有序点的索引查询与归一化阈值换算；并覆盖直方图桶、间隙排序、追加/同长重写/轮转、无变化判定、行缓存失效、整行选择、主题往返、右键查询转义、标签页记忆叶节点、`ui.conf` 解析、分列格子外高亮、时间格式、归并稳定性、过滤 DSL、查找匹配器、级别 token 边界、位图 rank/select、书签跨视图、重载书签策略、移除过滤级、视图名称/备注、插件探测与列切分、会话快照往返、声明式插件解析、`field:` 快速扫描与分词器一致性。
- 百万行基准 `cargo run --release --example perf -p neolog-plugins` 覆盖打开、五类过滤、无字段与 logfmt 两种 `field:` 扫描、查找扫描、可视行逐行解析与统计全量扫描，用于回归性能；行缓存的收益另用临时进程内基准测得（50 行 × 100 帧样式/span/LayoutJob 构建 3.97 ms → 94 µs），未作为常驻测试入库。
- 嵌套标签使用 egui RawInput 无头交互测试，覆盖标签切换、同级拖动、中键关闭、键盘导航、双击改名、树浮层和窄窗口高度。完整桌面窗口的字体与高 DPI 显示仍需人工验收。
- 持久化、跟随、位图、动态插件、选择/换行/列对齐、`☰` 菜单与快捷键入口（菜单与过滤栏共用同一组 setter，含侧栏/过滤栏收起与展开；顶部工具栏与独立菜单行已合并进单行外壳）与 P0/P1（查找与查找选项、全局搜索、跳转/缩放、统计页、间隙检测、折叠、结构化字段）均通过编译与核心单测；GUI 交互（`☰` 子菜单展开与置灰、`F9` 侧栏抽屉与点击日志区收起、快捷键、跟随、F5 重载、拖选、软换行、列对齐切换与格内拖选、查找栏、全局搜索结果、折叠徽标、统计页、直方图点击、重命名/备注、帮助/关于、MCAP 健康摘要、Topic 检索排序与预设、载荷检查/另存、三种结果导出、MCAP 分析工作台四页与实际 MCAP 文件的视觉/点击联动）未做自动化回归，因为当前环境禁止模拟鼠标/键盘输入，仅由代码路径与纯逻辑单测覆盖，建议手动验证一次。图表的 egui `RawInput` 无头单测已验证滚轮、单击、拖拽和框选事件路径，但不替代真实窗口中的视觉验收。
- 已知限制：文本选择不跨视图保留；`bm:` 是派发时快照；换行列宽为估算值。

### 普通日志的分析入口

- `app/text_tools.rs` 连接普通日志的 F7、F8、F9 和分屏选择。F7 复用已有的查找命中行号和曲线组件。统计页与过滤栏共用 StatsCache，兼容旧偏好 stats_open。F8 与 MCAP 共享开关。F9 的字段、高亮和书签各占一个切换页。
- `log_fields.rs` 按当前视图与会话版本分帧统计字段，值列表仅在选定字段时扫描。每行最多提取 512 个字段，结构化解析限 512 KiB，JSON 嵌套最多 12 层。分类和字段名表各限 1024 项，字段值列表按搜索词保留最多 200 种。详情的精确过滤与历史共用字段读取逻辑。
- `text_workbench.rs` 只保存命中行号和数值采样点，虚拟列表按需读取预览。曲线保留视图行号，时间缺失时以每行一毫秒的间隔映射横轴。时间排序用的全零填充值不会作为实际时间参与测量。
- `annotations.rs` 按事件首行管理笔记、跳转和分组导出。书签和高亮派生视图在对应数据变更后重算。笔记与规则启用状态写入会话，具名规则方案写入用户配置。A/B 锚点引用源文件行，文件重写时失效。


## 工作区交互与恢复

- `app/chrome.rs` 负责紧凑工具栏、命令与视图搜索、任务和通知。命令复用现有操作，文件与查询按当前会话的 ViewId 定位。`app/quick.rs` 根据所选文本和字段决定可用操作。
- `query_bar.rs` 和 `query_visual.rs` 共用原始查询字符串。条件标签只接受可往返的简单表达式，预览按视图、行版本、书签和高亮版本失效。输入防抖后提交后台采样任务。
- `app/workspace_ui.rs` 管理布局、预览和分屏。右侧查找及关联 ID 对齐在后台工作队列执行，切换视图时丢弃旧任务。布局保存在用户配置中，文件绑定留给会话管理。
- `app/undo.rs` 记录有限操作历史。书签与备注共享不可变快照。更新查询、校准和重建关闭分支走后台会话副本，只有版本和活动标签仍匹配时发布。`session/tabs.rs` 保存关闭分支的元数据并清空行集，释放普通磁盘文件，恢复时从源文件重建。内存示例保留自身数据。
- `app/report.rs` 在生成 HTML 前按选项处理日志、备注和元数据，再转义 HTML。预览只展示部分内容。导出仍使用临时文件完成后发布。
