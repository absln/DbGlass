# ER 图与迁移脚本规划

本文记录 DbGlass 两项功能增强的规划与任务拆解：**ER 图 / 表关系视图**与**结构对比 → 迁移脚本**。
规划基于 1.0.3 的现有代码结构，只涉及上层 UI 与通用模型，不改动数据库驱动协议层。

> **落地状态**：本文全部 7 项任务（`#14`–`#20`）已在 **1.0.4 / 1.0.5** 实现并提交，
> 实现集中在 `crates/dbglass-app/src/app/er.rs`、`crates/dbglass-app/src/app/sync.rs`
> 与 `crates/dbglass-core/src/sync.rs`，双语文案、图标、单元测试与 `CHANGELOG.md` 均已同步。
> 下文保留原始规划与分期，便于对照实际实现；唯一未做的子项见第六节「遗留」。

## 一、背景与现状核查

### 1.1 ER 图：元数据已齐备，视图缺失

`crates/dbglass-core/src/model.rs` 已有完整的关系元数据：

- `TableSchema.columns: Vec<ColumnDef>`，含主键标记、类型、长度、可空、默认值等；
- `TableSchema.foreign_keys: Vec<ForeignKeyDef>`，含 `columns`、`referenced_schema`、
  `referenced_table`、`referenced_columns`、`on_delete`、`on_update`；
- `Connection::list_tables(database)` 与 `Connection::table_schema(database, table)`
  （`crates/dbglass-core/src/driver.rs`）可直接拉取。

应用侧目前没有图形画布：gpui 界面只用了 `svg()` 加载图标，连线与命中测试需要在 `Div` 的 `paint`
回调中自绘。`MainTab`（`crates/dbglass-app/src/app/mod.rs`）现有 7 个主标签，需新增第 8 项。

### 1.2 迁移脚本：已有八成，应做增量增强

不要从零重做，现有能力已覆盖：

- `crates/dbglass-core/src/sync.rs`：`diff_schema` 比较列、索引、唯一键、检查、外键、排除约束、
  规则、分区与表选项，产出 `Vec<SchemaChange>`；`diff_rows` 产出 `DataDiff` / `RowChange`；
- `crates/dbglass-app/src/app/sync.rs`：`SyncSubTab::{Schema, Data, Sql}` 三个比对子页签，
  `generate_migration_sql` 生成结构 DDL 与数据 SQL，`order_plans_for_creation` 处理建表依赖顺序，
  `build_migration_script` 拼接 `-- DbGlass sync script` 头与逐表正文，
  `export_migration_sql` 通过系统保存对话框导出 `.sql`，同步配置也可保存。

因此本规划只补四个真实缺口：版本化与可执行性、跨引擎结构迁移、差异明细、幂等与回滚。

## 二、ER 图 / 表关系视图

### 2.1 入口与作用域

`MainTab` 新增 `ErDiagram`，配套 `assets/icons/er.svg`、`src/assets.rs` 注册与
`locales/zh-CN.yml` / `en.yml` 文案。作用域跟随连接树当前选中的连接、数据库或 schema；
多级 schema 引擎（PostgreSQL / SQL Server / Oracle）按 schema 过滤。

### 2.2 数据层（新增 `crates/dbglass-app/src/app/er.rs`）

```
ErGraph { nodes: Vec<ErTable>, edges: Vec<ErEdge> }
ErTable { name, schema, columns: Vec<ErColumn>, is_placeholder: bool }
ErColumn { name, type_text, nullable, primary_key, foreign_key }
ErEdge { from_table, from_columns, to_table, to_columns, on_delete, on_update }
```

- 由 `list_tables` + `table_schema` 抽取列与外键；边按 `columns` 与 `referenced_columns`
  的位置一一配对，保留 `on_delete` / `on_update`。
- `referenced_schema` 为空时归一化为当前 schema；跨 schema 或跨库引用生成占位节点，
  避免悬空连线。
- **性能约束**：大库不能无脑拉取全量 `table_schema`。加载需并发限流（约 8 路）、带进度与取消；
  默认可只加载有外键关系的表，无关系表按需加载；结果按 `profile + database` 缓存。
- 图构建与边配对做成纯函数并补单元测试，不依赖真实数据库。

### 2.3 布局与渲染

- **拓扑分层布局**：按外键依赖给表分列，连线从子表外键列指向父表主键列；节点防重叠，
  先保证稳定不跳动，不做复杂力导向物理模拟。
- **节点卡片**：表名（schema 限定）、PK / FK 标记、列名、类型、可空标记。
- **连线**：在 `Div` 的 `paint` 回调中自绘，起点与终点定位到具体列行。
- **视图控制**：缩放、平移、适应窗口、搜索定位表。

### 2.4 交互与导出

| 能力 | 说明 |
| --- | --- |
| 节点拖拽微调 | 拖动后固定位置，重新布局可一键复位，布局不因刷新跳动 |
| 悬停边高亮 | 高亮两端对应列，显示 `ON DELETE` / `ON UPDATE` 动作 |
| 筛选 | 仅显示选中表及 1 跳邻居；隐藏无关系表 |
| 跳转 | 双击节点打开表设计器或表数据；右键菜单打开 / 设计 / 复制 DDL |
| 导出 | 工具栏导出 SVG 与 Graphviz `.dot` 文本 |

### 2.5 分期

| 阶段 | 内容 |
| --- | --- |
| P0 | `ErGraph` 模型 + 限流加载 + 只读画布（节点卡片、连线）+ 缩放平移 |
| P1 | 节点拖动、悬停高亮、筛选、双击跳转、导出 SVG / `.dot` |
| P2 | 布局保存到 `settings.json`（按 profile + database）；拖拽连线生成外键 DDL，复用 `Connection::save_table_schema` |

### 2.6 风险

- gpui 无现成图形场景组件，连线绘制与命中测试需自实现，注意高 DPI 与主题色跟随 `theme`；
- 大库元数据加载慢，必须限流、可取消、带缓存，否则会阻塞 UI；
- 跨 schema / 跨库外键与无外键约束的"逻辑引用"要显式区分，避免误连线。

## 三、结构对比 → 迁移脚本（增量增强）

以 `SyncSubTab::Sql` 与 `export_migration_sql` 为基座，补四个缺口。

### 3.1 版本化、事务包裹与编辑器执行（P0）

- 脚本头增加版本号/时间戳、源与目标结构指纹、对比时间，保留现有 mode / source / target / tables 信息；
- 按目标引擎是否支持 DDL 事务决定是否包裹 `BEGIN` / `COMMIT`；
- 导出可选「仅结构 / 结构 + 数据」，数据部分受 `SYNC_SCRIPT_MAX_ROWS` 限制并明确提示截断；
- 新增「在 SQL 编辑器中打开并执行」按钮，复用现有语句拆分与多结果页执行流程。

### 3.2 跨引擎方言映射与差异明细（P1）

- 现状：跨引擎同步时，目标已存在的表只能输出 `-- skipped: no DDL could be generated`。
- 增加通用类型到目标 `DriverDialect` 的映射草案（如 `AUTO_INCREMENT` ↔ `IDENTITY`、
  `DATETIME` ↔ `TIMESTAMP`），生成 `CREATE` / `ALTER` 草案并显式标注「需人工复核」。
- 为 `SchemaChange` 增加 `detail` 字段：索引、外键、约束等对象目前只记
  `+ INDEX \`name\``，补完整定义对照，让评审者不用来回切 DDL 窗格。

这一条最贴合「国产与老版本数据库兼容」的产品定位。

### 3.3 幂等选项与 Up/Down 回滚段（P2）

- 按目标 `DriverDialect` 开关生成 `IF NOT EXISTS` / `IF EXISTS` 幂等语句；
- 脚本输出 `Up` 与 `Down` 两段，`Down` 段给出删列、删索引、删外键、删表的反向语句；
- 语句分隔遵循 `crates/dbglass-core/src/split.rs` 的拆分规则；
- 在导出页与 SQL 预览中提供开关与对照展示。

### 3.4 分期

| 阶段 | 内容 |
| --- | --- |
| P0 | 版本化脚本头 + 事务包裹 + 仅结构/结构+数据 + 编辑器打开执行 |
| P1 | 跨引擎方言映射草案 + `SchemaChange.detail` |
| P2 | 幂等选项 + Up/Down 回滚段 |

## 四、开发任务映射

两条主线相互独立，均已按下表依赖顺序完成并提交。

| 任务 | 内容 | 依赖 | 状态 |
| --- | --- | --- | --- |
| `#14` | ER 图数据模型与元数据限流加载 | — | 完成（1.0.4） |
| `#15` | ER 图入口接入与只读画布渲染 | `#14` | 完成（1.0.4） |
| `#16` | ER 图交互与导出 | `#15` | 完成（1.0.5） |
| `#17` | ER 图布局持久化与图上建外键 | `#16` | 完成（1.0.5） |
| `#18` | 迁移脚本版本化、事务包裹与编辑器执行 | — | 完成（1.0.4） |
| `#19` | 跨引擎方言映射与结构差异明细 | `#18` | 完成（1.0.5） |
| `#20` | 迁移脚本幂等选项与 Up/Down 回滚段 | `#19` | 完成（1.0.5） |

## 五、验收标准

1. **ER 图**：切换连接/数据库后能稳定生成关系图，外键连线与列一一对应，跨 schema 引用
   显示为占位节点；大库加载可取消且不阻塞界面；导出的 SVG / `.dot` 可正常打开。
2. **迁移脚本**：导出的 `.sql` 带版本与来源信息、事务边界按方言正确；可在 SQL 编辑器直接
   打开执行；跨引擎对比常见类型能产出带复核提示的 DDL 草案；`Down` 段能撤销 `Up` 段的结构变更。
3. **通用**：新增文案补齐中英文双语；相关纯逻辑补单元测试；遵循项目「每次版本变更记入
   `CHANGELOG.md`」的约定。

## 六、遗留

2.4 中的「右键菜单（打开 / 设计 / 复制 DDL）」未做，当前以双击跳转「表」页与悬停动作条替代。
