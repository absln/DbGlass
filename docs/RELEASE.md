# 发布与部署契约（FastCompare / DbGlass / MarkDocs 三仓共用）

三款应用是同一套基础架构的三个实例：同样的 crate 分层（`*-core` + `*-app`）、同样的
版本真源、同样的打包步骤、同样的清单格式、同样的 CI/release 两个作业。
**下面这些文件在三仓库里逐字节相同**，改一处就必须三处一起改：

| 文件 | 作用 |
| --- | --- |
| `tools/release/make-manifest.mjs` | 生成 `schema 1` 清单（`latest.json`） |
| `.github/workflows/ci.yml` | fmt + clippy（带注解）+ test（带注解）+ audit + Windows release 闸门 |
| `.github/workflows/release.yml` | `build`（编 + 打包，打包逻辑就在这份 workflow 里）→ `publish`（发版 + 提交清单） |

每个仓库只允许在 workflow 顶部的 `env:` 块与 `build`/Package 步骤里的名字处写自己的
App 名与产物名。除此之外不应该有差异。

## 版本真源

只有一处：根 `Cargo.toml` 的 `[workspace.package].version`。
应用内比较、git tag、清单里的 `version`、发布资产名，四处必须是同一个数；
`release.yml` 的 `Check version matches the tag` 会校这一条。

## 产物与命名

只有一个发布目录：**`dist/`**（已进 `.gitignore`）。所有平台的包都往这里摊，文件名自带平台串：

```
<App>-<version>-<platform>.zip        # Windows 绿色包
<App>-<version>-<platform>.tar.gz     # Linux / macOS 包
<asset>.sha256                        # 与 sha256sum 输出同格式
latest.json                            # 清单（GitHub 下载地址，收全所有平台）
```

`<platform>` 是 `windows-x64` / `windows-arm64` / `linux-x64` / `linux-arm64`（FastCompare、DbGlass），
MarkDocs 的前两档历史串是 `win64` / `win64-arm64`（老客户端地址模板依赖，不改）。
客户端就是按资产名里的这个子串认领自己那一份，**不要随手改**；匹配时必须要求平台串后面紧跟
`.zip` / `.tar.gz`，否则 `win64` 会把 `win64-arm64` 一起认走。

## 多平台

平台上的一切差异都收敛到 `build.matrix` 的一行（`os` + `platform`）与 `Package` 步骤里的
一个分支（Windows 出 `zip`、Linux/macOS 出 `tar.gz`）：

- `platform` 只影响资产名。
- **同一个版本可以反复跑**：`dist/` 不清空，各平台的包与 `.sha256` 累积并存；
  每跑一次都会重出清单，`make-manifest.mjs` 把 `dist/` 里本版本的所有资产一次收全，
  所以清单天然带多条 `assets`，客户端按平台串自己挑。
- CI 里 `build.matrix` 一条腿一个平台，各传各的 artifact；
  `release` 用 `download-artifact` 的 `merge-multiple` 合并回 `dist/`，再重出清单——**不能**
  直接用某条腿生成的那份清单，否则只会有自己平台的包。

当前平台覆盖：

| 仓库 | 平台 |
| --- | --- |
| DbGlass | windows-x64、windows-arm64、linux-x64、linux-arm64、macos-x64、macos-arm64（后两个包由 `macos-15` 上的两条腿出，x64 交叉编译；UPX + CNB 镜像） |
| FastCompare | windows-x64、windows-arm64、linux-x64、linux-arm64（Linux 腿需 apt 装 GTK/Wayland/X11，见 `release.yml`） |
| MarkDocs | win64、win64-arm64、linux-x64、linux-arm64（资产名仍沿用历史串 `win64`，`win64-arm64` 靠「平台串后紧跟扩展名」与 x64 区分） |

加一条平台 = 矩阵里加一行 + 在那个 runner 上装好系统依赖，脚本不用改。

两条 macOS 腿（`aarch64-apple-darwin` / `x86_64-apple-darwin`）都跑在 `macos-15` 上，本账户同一时刻
只给一台 macOS runner，并排排队时后到的那条排满 15 分钟会被置 `cancelled`。矩阵里用不了 `needs:`，
所以 `build` 作业带了一个 `concurrency` 组：两条 mac 腿共用一个组名（非 mac 腿各用各的 target），
同组最多一个在跑、一个在等。另外 `release` 作业最后一步会核六平台包是否齐全——发布照旧（某一腿失败
不影响用户下到别平台的包），但缺包会把 run 标红，不再「少一个平台却全绿」（v0.1.28 就少了 macos-x64）。

Linux 包用 `.tar.gz`（不装 zip 也能解），Windows 包用 `.zip`；客户端按 `PLATFORM` 常量认领自己那一份。
Linux 上替换自身的权限（`chmod +x`、原子改名）尚未实机验证，首次发 Linux 版时需人工装一次确认。


## 清单格式（schema 1）

```json
{
  "schema": 1,
  "releases": [
    {
      "version": "0.1.4",
      "date": "2026-12-20T00:00:00Z",
      "assets": [
        { "name": "FastCompare-0.1.4-windows-x64.zip",
          "url": "https://github.com/absln/FastCompare/releases/download/v0.1.4/FastCompare-0.1.4-windows-x64.zip",
          "digest": "sha256:…" }
      ]
    }
  ]
}
```

只列本次版本的资产（`make-manifest.mjs` 会按 `-<version>-` 过滤，dist 里留着的历史包不会混进来）。
客户端装之前核对 `digest`，所以换 CDN、走镜像都不影响安全性。

三款应用的解析都在各自 `crates/*-app/src/update.rs`，都吃这份 schema 1；
MarkDocs 还额外兼容 0.2.2 及更早发的那种扁平 `{version,url,sha256_url}`，老用户不会卡住。

## 发一次版

```powershell
# 1. 改版本（唯一真源）
#    Cargo.toml -> [workspace.package] version = "0.1.4"
# 2. 打 tag 推上去，六平台包与清单都交给 CI
git tag -a v0.1.4 -m "DbGlass 0.1.4"
git push origin v0.1.4
```

`release.yml` 收到 `v*` tag 后：各平台腿各编各的包并上传 artifact，`release` 作业合并成
`dist/` 后重出清单、发 GitHub Release，`publish-cnb-manifest` 再把 `latest.json` 提交回默认分支。
本地不再需要（也没有）出包脚本，要本地产物就直接 `cargo build --release` 手动打包。

## 镜像

- **CNB**：GitHub 侧不再推送 release 资源。`publish-cnb-manifest` 作业把 `latest.json` 提交回默认分支，
  镜像仓库（`cnb.cool/absln/dbglass`）因此总能读到当前版本的清单；GitHub 的 release 始终是权威版本。
  构建与部署配置见 <https://docs.cnb.cool/en/build/deploy.html>。

## 打包实现只有一处

`release.yml` 的 `Build` + `Package` 步骤是唯一的打包实现：编 `--release`、组装 `stage/`、
压成 `zip` / `tar.gz`、出 `.sha256`。三仓逻辑相同，只有 App 名、可执行文件名、
macOS 的 `packaging/macos/Info.plist` 不同。本地与线上因此天然同构，出问题直接对照 CI 日志。
