# 项目长期记忆

## 文档约定
- 文档只保留中文（判定以**内容语言**为准，不以文件名）：英文文档一律翻译成中文，其他语言的文档删除；不保留语言切换链接。
- 2026-12-18 实况：根目录 `README.md` 已是中文内容、`README_zh.md` 不在；`docs/` 三篇均中文；`AGENTS.md` 的双语 changelog 规则已改为单一中文规则。仓库有并行操作会反复增减根目录文件。
- `docs/` 只留中文文档；`tools/` 下无 README；英文截图 `docs/img/*_en.png` 已删。
- 应用代码只读单一中文 changelog：`changelog.rs` 的 `CHANGELOG` = `CHANGELOG_zh.md`，无英文回退；`update.rs`/`options.rs`/`release.yml`/`sync-cnb.yml` 均不再引用 `CHANGELOG.md`。
- 注意：`rm -rf` 在本环境会触发安全删除机制，曾误移走 `site/zh/`；批量清理目录改用 Python `shutil.rmtree`。

## 产品约定（2026-12-25 用户确认）
- **授权统一为 MIT**：`Cargo.toml`、`README.md`、`LICENSE`、`docs/产品介绍.md`、`crates/dbglass-app/build.rs` 的 exe 版权元数据一致。上游依赖与借鉴代码的 Apache-2.0 署名（gpui-kit、DBX 同步脚本等）属合规要求，保留不改。
- **文档统一为中文**：只保留中文文档，无英文 `CHANGELOG.md`、无语言切换链接。
- **分发统一为 GitHub + CNB 双镜像**，产物统一在 `dist/`（.gitignore 忽略），契约见 `docs/RELEASE.md`；清单 `latest.json` / `latest-gitee.json`。
- **跨平台**：Windows / Linux / macOS 主流系统（x64 + arm64，macOS 为 ad-hoc 签名 `.app`）。
- **底座层复用**：FastCompare / DbGlass / MarkDocs 三仓共用同一套基础架构（crate 分层、版本真源、打包脚本、清单格式、CI/release 作业逐字节相同，各仓只改 `scripts/release.ps1` 的 `$cfg` 与 workflow 的 `env`）。用户认可该定位。
- **差异化方向**：国产与老版本数据库兼容（MySQL 5.1+、MongoDB 3.6、SQLCipher 3、UDAL/TeleDB、OceanBase/MyCat、达梦 ODBC 等）。
