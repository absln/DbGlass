# 更新源：GitHub + CNB

把基于 GitHub REST API 的更新检查替换为**静态发布清单**：该清单可同时由 GitHub Releases 和
**CNB（cnb.cool）镜像**提供，支持用户选择来源并自动回退。参考设计：DBX（`t8y2/dbx`），它在
Tauri 的更新器中实现了同样的思路。

## 1. 当前检查为什么失败（issue #61）

`crates/dbglass-app/src/app/update.rs` 的一切都通过
`self_update::backends::github::Update` 驱动，它会：

- 用 `GET https://api.github.com/repos/absln/dbglass/releases?per_page=100` 列出发布
  （未认证：**每个出口 IP 每小时 60 次请求**，在 NAT/CGNAT/代理之后是共享的），以及
- 通过 `GET https://api.github.com/repos/absln/dbglass/contents/<file>` 读取更新日志
  （`fetch_repo_file`，第二个配额消耗点）。

共享配额耗尽后，GitHub 返回 403 + "rate limit exceeded" —— 正是 issue 里截图的情况。
`self_update` 将其暴露为 `RateLimited`，并且有意不重试。另有两个问题雪上加霜：GitHub API
在中国大陆访问缓慢且不稳定，而归档包下载本身还要走到 `objects.githubusercontent.com`。

已安装的 0.1.13–0.1.18 二进制无法就地修复；修复必须落在一个彻底不再使用 REST API 的新版本中。

## 2. DBX 的做法（已对照源码核实）

- 更新器读取作为发布资源附带的**静态 `latest.json`**（Tauri 格式）；端点依次为
  `https://dl.dbxio.com/releases/latest/latest.json`，然后
  `https://github.com/t8y2/dbx/releases/latest/download/latest.json`。
- 整个仓库**连同标签**用 token 镜像到 CNB
  （`https://cnb:<token>@cnb.cool/dbxio.com/dbx.git`，`git push --all/--tags --force`）。
- `.github/scripts/sync-cnb-release.mjs` 通过 Open API 把每个 GitHub 发布镜像到 CNB：
  创建/更新发布、请求资源上传地址、`PUT` 上传字节到对象存储、`POST` 校验地址、按需清理过期资源。
- CNB 上托管的 `latest.json` **仍然包含 GitHub 的资源 URL**；应用会把
  `https://github.com/t8y2/dbx/releases/download/<tag>/<file>` 改写为
  `https://cnb.cool/dbxio.com/dbx/-/releases/download/<tag>/<file>`，并把官方 URL 保留为每次下载的
  回退候选。
- 更新源（官方 / CNB / AtomGit）是持久化设置；选择 CNB 时检查端点变为
  `https://cnb.cool/dbxio.com/dbx/-/releases/download/<tag>/latest.json`，下载候选按顺序尝试
  （CNB → 自有 CDN → GitHub）。
- DBX 采用 Apache-2.0 协议，因此同步脚本可在注明出处的前提下借鉴。

已在线上平台核实的事实（公开仓库无需认证）：

- `https://cnb.cool/<repo>/-/releases/latest/download/<asset>` 解析到**最新**发布的资源
  （稳定 URL；用 DBX 的 `latest.json` 验证过，无重定向，带 `Content-Length`）。
- `https://api.cnb.cool/<repo>/-/releases/...` 需要 `Authorization: Bearer <token>`（不带则 401）
  和 `Accept: application/vnd.cnb.api+json`。**应用绝不能调用它**——只有 CI 才调用。
- 仓库 `absln/dbglass` 已存在于 CNB（公开，创建于 2026-11-28），在首次镜像推送分支和标签之前为空。

## 3. 设计

### 3.1 用静态清单替代 API

`self_update 1.3`（已在依赖树中）提供了一个与具体服务无关的 **`manifest` 后端**：它获取一个
JSON 文档、解析发布列表、比较 semver、按 `PLATFORM`/`BIN_NAME` 选择资源、带进度下载、校验
`sha256` 摘要，并走同一套解压/安装流程——包括 macOS 的 **bundle 模式**
（`bundle_path_in_archive`）。没有 API、没有配额，只有一次很小的 HTTPS GET。

在根 `Cargo.toml` 中增加 feature：

```toml
self_update = { version = "1.3", default-features = false, features = [
    "manifest", "checksums",   # new
    "ureq", "rustls", "native-certs",
    "archive-zip", "compression-zip-deflate",
    "archive-tar", "compression-tar-gz",
] }
```

（`github` feature 可保留，作为清单出现之前那些发布的最后回退手段。）

### 3.2 清单放在哪里

两个稳定 URL、相同的 JSON、每个来源各一份：

```rust
const GITHUB_MANIFEST: &str =
    "https://github.com/absln/dbglass/releases/latest/download/latest.json";
const CNB_MANIFEST: &str =
    "https://cnb.cool/absln/dbglass/-/releases/latest/download/latest.json";
```

`releases/latest/download/<asset>` 不是 REST API：它只是重定向到最新非草稿发布的资源，没有速率限制。
凡是使用新工作流的发布都会附带 `latest.json`，因此该 URL 长期有效。

清单内容（`schema: 1`，与 `self_update` 解析的格式完全一致）：

```json
{
  "schema": 1,
  "releases": [
    {
      "version": "0.1.19",
      "date": "2026-11-28T12:00:00Z",
      "assets": [
        {
          "name": "DbGlass-0.1.19-windows-x64.zip",
          "url": "https://github.com/absln/dbglass/releases/download/v0.1.19/DbGlass-0.1.19-windows-x64.zip",
          "digest": "sha256:2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824"
        }
      ]
    }
  ]
}
```

- `version` 是裸 semver（不带 `v`），与 `CARGO_PKG_VERSION` 比较。
- 资源 `name` 必须继续包含 `DbGlass` 和 `PLATFORM` 标记
  （`windows-x64`、`macos-arm64` 等）——与现在保持一致。
- `digest` 让被损坏或被篡改的镜像在安装前就失败（`.verify_release_digest`）。
- **GitHub 那份**指向 GitHub 的资源 URL；**CNB 那份**通过把 URL 前缀改写为
  `https://cnb.cool/absln/dbglass/-/releases/download/` 生成。在发布时完成改写（而不是像 DBX 那样
  放在应用里），可以让客户端不带镜像相关的 URL 逻辑，也让每个来源的清单能独立校验。

### 3.3 来源选择与回退

在 `crates/dbglass-config/src/lib.rs` 中实现为两个显式来源（`"github"` / `"cnb"`，写入
`settings.json`，默认 GitHub），并在 `update.rs` 中排成尝试列表：

```rust
pub enum UpdateSource {
    #[default]
    Github,
    Cnb,
}

fn manifest_urls(source: UpdateSource) -> [&'static str; 2] {
    match source {
        UpdateSource::Github => [GITHUB_MANIFEST, CNB_MANIFEST],
        UpdateSource::Cnb => [CNB_MANIFEST, GITHUB_MANIFEST],
    }
}
```

- **先尝试所选来源，再尝试另一个。** 两份清单内容相同，因此镜像故障、漏传资源或主机被墙都不会让
  更新消失，这个选择也不会把更新功能锁死。
- 仅作最后手段：两份清单都缺失时（本次改动之前发布的版本，或手工创建的发布），回退到现在的
  `github` 后端。该路径仍可能被限流，但因为它不再是常规路径，可以接受。
- 检查超时很短（每份清单 `10 s`）；安装构建器保留常规超时，因为归档包有几十 MB。
  `self_update` 的 `RateLimited` 不重试，其他传输错误则继续尝试下一个来源。
- 安装从所选来源开始走同一份列表，因此从 CNB 检查就从 CNB 下载。

### 3.4 不依赖 API 的发布说明

`fetch_repo_file(file, source)` 改为读取普通文件而不是 `api.github.com`，回退顺序相同
（contents API 保留为最后手段）：

- CNB：`https://cnb.cool/absln/dbglass/-/git/raw/main/CHANGELOG.md`（以及 `CHANGELOG_zh.md`；
  `Sync to CNB` 会镜像分支，因此无需额外的发布资源）。
- GitHub：`https://raw.githubusercontent.com/absln/dbglass/main/CHANGELOG.md`。

`changelog::version_notes(version, language, fetch)` 保持不变，只替换读取器。这去掉了第二次
REST 调用，并让 选项 → 关于 的 更新日志 在 CNB 离线的情况下也能工作。

### 3.5 代码改动（逐文件）

按下述方式实现。

`crates/dbglass-app/src/app/update.rs`

1. `UpdateSource`、清单 URL 常量，以及 `manifest_urls` / `changelog_urls`。
2. `check_latest(source, language)` 逐份尝试清单：
   ```rust
   for url in manifest_urls(source) {
       let updater = Update::configure()
           .manifest_url(url)
           .bin_name(BIN_NAME)
           .target(PLATFORM)
           .current_version(APP_VERSION)
           .timeout(UPDATE_SOURCE_TIMEOUT)
           .build()?;
       let releases = updater.get_latest_release()?;
       if !releases.is_update_available()? { return Ok(None); }
       let release = releases.latest().cloned().expect("update is available");
       return Ok(Some((release.version().to_string(), release_notes(&release, language, source))));
   }
   ```
   以 `github::Update`（`check_github_api`）作为最终回退，并汇总错误。
3. `install_latest(source, progress)` 按 URL 逐个尝试 `manifest::Update`：
   ```rust
   builder.manifest_url(url)
       .bin_name(BIN_NAME).target(PLATFORM)
       .current_version(APP_VERSION)
       .verify_release_digest(true)
       .no_confirm(true).show_output(false)
       .show_download_progress(false)
       .progress_callback(..);
   configure_macos_layout_manifest(&mut builder);   // same bundle/bare-exec logic
   ```
   然后以 `install_github_api` 作最后手段。下载失败发生在运行中的二进制被替换之前，因此尝试下一个来源是安全的。
4. `fetch_repo_file(file, source)` 依次读取上述仓库原始文件、另一个来源，最后才是 contents API。
5. `UpdateStatus`、进度通道、标题栏按钮和 关于 布局保持不变。

`crates/dbglass-config/src/lib.rs`

- `UpdateSource`（`Github` / `Cnb`，JSON 中为 `"github"` / `"cnb"`）。
- `AppSettings::update_source` 带 `#[serde(default)]`（旧文件读作 GitHub），纳入
  `load_settings`/`save_settings` 和 `Default`。
- `SETTINGS_VERSION` 18 → 19；无需重写数据，默认值即可覆盖旧文件。

`crates/dbglass-app/src/app/options.rs`

- 关于 页的 更新源 下拉框是 `AppView` 上的一个实体（`update_source_combo`），在首次打开选项时构建；
  其值与所有其他选项设置一样是**暂存**的（`options_update_source`），由 `apply_options` 在 确定 时
  持久化，因此 取消 会丢弃它。但窗口打开期间它并非闲置：检查和安装都会读取暂存值
  （`update.rs::active_update_source`），选用另一个来源会立即发起检查，于是下拉框下方的状态行不会
  一直显示上一个主机的结果。未应用就关闭时会按已保存的来源重新检查；无论哪种情况，被取代的检查都会
  通过 `AppView::update_check_serial` 忽略，因为它的结果描述的是已不再显示的主机。
- `options_about_body`（在 `update.rs` 中）把它渲染在 检查更新 下：更新源 + GitHub / CNB。

语言包键名（三个文件：`en.yml`、`zh-CN.yml`、`ru.yml`）：`about.update_source`。

### 3.6 CI：生成清单并镜像到 CNB

已在本仓库实现：

- `tools/release/make-manifest.mjs` —— 从资源目录写出 schema-1 清单（每个归档包计算 sha256，
  通过 `--base-url` 生成 GitHub 或 CNB 的 URL）。仅依赖 Node，无需额外 action。
- `.github/workflows/release.yml` —— `release` job 把它生成到 `dist/latest.json`，是六个归档包之外
  **唯一**的额外资源（更新日志仍留在仓库中，因此发布页保持为下载列表）；随后
  `softprops/action-gh-release` 照旧上传 `dist/*`。
- `.github/workflows/sync-cnb.yml` —— 一个可复用工作流（也可用标签 `workflow_dispatch`）负责镜像：
  1. 镜像分支和标签（用带 token 的 URL 执行 `git push cnb`，分支先取到
     `refs/mirror/branches/*`，这样即便在游离标签检出状态下也能推送它们）；
  2. 用 `gh release download "$TAG"` 取回确切已发布的资源，再把三份更新日志复制进上传目录——
     这些是仅为 CNB 保留的资源，供早于原始文件读取器的构建（0.1.19 及更早）使用，其 CNB 来源会在
     发布的下载前缀下查找 `CHANGELOG*.md`；GitHub 发布从不携带它们；
  3. 用 `--base-url https://cnb.cool/absln/dbglass/-/releases/download/<tag>/` 重新生成清单
     （摘要不变）；
  4. `node .github/scripts/sync-cnb-release.mjs` 以 `make_latest: "true"` 创建/更新 CNB 发布并上传
     所有资源——`latest.json` **最后**上传，这样 `latest` 别名绝不会指向一个清单所引用文件仍在上传中的发布；
  5. `curl` 镜像后的 `latest.json`，打印其版本号和资源数量。
- `.github/workflows/release.yml` 的 `mirror-cnb` job（`needs: release`）为推送的标签调用该工作流。
  GitHub 的 `continue-on-error` **不支持用在 `uses:` job 上**，因此镜像失败会让该 job 变红，而 GitHub
  发布仍已发布；可在 Actions 页用该标签重跑 `Sync to CNB` 修复。

脚本使用的 CNB Open API 调用（均已对照 `https://api.cnb.cool/swagger.json` 核实）：

| 步骤 | 请求 |
| --- | --- |
| 查找发布 | `GET /{repo}/-/releases/tags/{tag}` |
| 创建发布 | `POST /{repo}/-/releases` `{tag_name,name,body,prerelease,make_latest:"true"}` |
| 更新发布 | `PATCH /{repo}/-/releases/{id}` |
| 上传槽位 | `POST /{repo}/-/releases/{id}/asset-upload-url` `{asset_name,size,overwrite}` → `{upload_url,verify_url}` |
| 上传字节 | `PUT <upload_url>`（`application/octet-stream`） |
| 确认 | `POST <verify_url>` |
| 清理过期 | `DELETE /{repo}/-/releases/{id}/assets/{asset_id}` |

请求头：`Accept: application/vnd.cnb.api+json`、`Authorization: Bearer ${CNB_TOKEN}`。

仓库所需的一次性配置（由维护者完成）：

- cnb.cool 上的公开仓库 `absln/dbglass`（已创建），
- 一个 CNB 访问令牌：个人设置 → 访问令牌（`https://cnb.cool/profile/token`）→ 添加访问令牌，
  具备本仓库的写权限（代码仓库读写，同时覆盖发布）→ 存入 GitHub secret `CNB_TOKEN`，
- 可选仓库变量 `CNB_REPOSITORY`（默认 `absln/dbglass`）。

为已有发布补做镜像（或重试失败的镜像）：Actions → **Sync to CNB** → Run workflow 并填入标签，
例如 `v0.1.18`。Git 登录用户名为 `cnb`、密码为该令牌；同一令牌也是 Open API 的 `Bearer` 值。

## 4. 边界情况与应对措施

| 风险 | 应对措施 |
| --- | --- |
| CNB 的 `latest` 别名落后于 GitHub | 发布以 `make_latest: "true"` 创建；每发布的清单按版本区分，选择 GitHub（或其回退）总能看到更新 |
| 镜像上传到一半失败 | job 最后上传 `latest.json`；客户端回退到 GitHub 清单，它始终拥有全部资源 |
| CNB 不可用 / 在中国大陆之外被墙 | 先尝试所选来源，一次短超时后再尝试另一个，因此 GitHub 仍能响应 |
| 旧发布缺少清单 | 最终回退到当前的 `github` 后端（会被限流，但仅此一种情况） |
| 检查/安装版本漂移（两步之间发布了新版本） | 安装时把 `status.version()` 与检查时存下的版本比较，不一致则报告 |
| 镜像资源被损坏 | 清单中的 `sha256` 摘要、`verify_release_digest(true)`、`checksums` feature |
| macOS bundle 安装 | 清单后端走同一套安装流程；`configure_macos_layout`（bundle 与裸 exe）原样应用于清单构建器 |
| 令牌泄露 | `CNB_TOKEN` 只是 GitHub Actions secret；应用从不向 CNB 认证 |
| 复用 DBX 代码 | Apache-2.0；借鉴的脚本中保留版权/出处声明 |
| 已安装的 0.1.13–0.1.18 | 无法就地修复；需要一次成功的手工下载（CNB 镜像链接已加入发布说明/README）才能到达首个基于清单的版本 |

## 5. 测试计划

- 单元测试（`update.rs`）：CI 脚本生成的清单 JSON 能被
  `self_update::backends::manifest::parse_manifest` 解析、摘要字段保留、所选来源的 URL 在
  `manifest_urls` 中排在首位，以及说明读取器能把来源映射到预期 URL。
- 已忽略的网络测试（`#[ignore]`）：获取两份稳定清单，断言版本等于最新标签，且存在带 `sha256:` 摘要的
  `DbGlass-<version>-<PLATFORM>.*` 资源。
- 手工测试：关于 → 检查更新，把 `https_proxy` 指向某个来源的失效端点，确认另一个来源仍能响应；
  分别从两个来源各安装一次；macOS 的 bundle 与裸安装都保持完好。
- CI：用已有标签 `workflow_dispatch` 触发镜像 job，然后 `curl` 稳定的 CNB
  `latest.json`、镜像后的 `CHANGELOG.md` 原始文件和一个归档包；核对 `Content-Length` 与摘要。
- 合入前执行 `cargo fmt --all`、`cargo build`、`cargo test --workspace`、
  `cargo clippy --workspace --all-targets -- -D warnings`（依 AGENTS.md）。

## 6. 上线步骤

1. 仓库已存在于 `https://cnb.cool/absln/dbglass`；创建访问令牌
   （`https://cnb.cool/profile/token`）并添加为 GitHub secret `CNB_TOKEN`
   （Settings → Secrets and variables → Actions → New repository secret）。
2. 应用与 CI 改动已就位；其后的首个发布会写出 `latest.json` 并自动镜像到 CNB
   （版本号由维护者决定；两份更新日志在同一次提交中写入各自章节）。
3. 在首个清单发布出现之前，手工为当前发布补做：Actions → **Sync to CNB** → Run workflow 填
   `v0.1.18`（这会镜像分支、标签和 0.1.18 归档包，并为它生成清单）。早于清单代码的构建仍使用
   REST API，因此在更新一次之前不受镜像影响。
4. 在 issue #61 中回复 CNB 下载链接，并说明下一个版本不再访问 GitHub REST API。
5. 后续（不在本次改动内）：新增 AtomGit/Gitee 作为额外的 `UpdateSource` 取值（抽象本身与来源无关）、
   beta/预发布通道，以及用于测试的可选 `DBGLASS_UPDATE_SOURCE` 环境变量覆盖。

本文档所述的 Rust / 设置 / UI 改动，以及发布工作流与镜像脚本均已实现；剩余工作只有上面的一次性
令牌配置和发布本身。
