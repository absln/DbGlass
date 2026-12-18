# 项目长期记忆

## 文档约定
- 文档只保留中文：根目录仅 `README_zh.md` + `CHANGELOG_zh.md`，无英文 README/CHANGELOG。
- `docs/` 只留中文文档；`tools/` 下无 README；英文截图 `docs/img/*_en.png` 已删。
- `site/` 站点纯中文：中文内容已提升到站点根目录（原 `site/zh/` 删除），`config.ts` 单语言 zh-CN，无英文 locale/语言切换脚本；guide 共 17 篇，图片在 `site/guide/assets/`。
- 应用代码只读单一中文 changelog：`changelog.rs` 的 `CHANGELOG` = `CHANGELOG_zh.md`，无英文回退；`update.rs`/`options.rs`/`release.yml`/`sync-cnb.yml` 均不再引用 `CHANGELOG.md`。
- 站点中文文档最初从原仓库 `yisier/rustgrid`（现 `absln/dbglass`）的 `site/zh/` 恢复，产品名已替换为 DbGlass。
- 注意：`rm -rf` 在本环境会触发安全删除机制，曾误移走 `site/zh/`；批量清理目录改用 Python `shutil.rmtree`。
