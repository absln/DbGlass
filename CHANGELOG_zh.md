# 更新日志

[English](CHANGELOG.md) | 简体中文

本文件记录 DbGlass 的每个版本变更。格式参考
[Keep a Changelog](https://keepachangelog.com/zh-CN/1.1.0/)，版本号遵循
[语义化版本](https://semver.org/lang/zh-CN/)。

## [0.1.28] - 2026-12-22

### 新增

- 连接树：表下的字段行右键可“复制字段名”或“复制字段名和类型”（字段名按连接方言加引号）。

### 变更

- 发布：恢复 macOS 渠道，CI 产出 `macos-arm64` 与 `macos-x64` 的 `DbGlass.app` 压缩包（ad-hoc 签名，最低 macOS 12）。
- 镜像：CNB 令牌改为从 `CNB_TOKEN` 环境密钥读取，镜像任务不再要求仓库级密钥。

## [0.1.27] - 2026-12-17

### 新增

- 备份：PostgreSQL 的数据改用服务端 `COPY` 通道导出、以 `COPY … FROM STDIN` 还原（带 `GENERATED ALWAYS AS IDENTITY` 列的表仍走 `INSERT … OVERRIDING SYSTEM VALUE`）。归档按对象记录行编码；容器格式升至版本 2，版本 1 的旧档案不再读取。
- 备份：用户自定义类型（PostgreSQL 枚举与域）成为独立的“类型”分组，出现在对象树、备份容器以及 `dbg --objects` 中。还原时类型先于表创建，引用枚举列的表不再报 `type "…" does not exist`。
- SQL 导出：导出的脚本会先写出表所依赖的 `CREATE TYPE`/`CREATE DOMAIN` 语句。
- 备份：`lower(email)` 这类表达式索引改用服务端 `pg_get_indexdef` 原文导出，此前备份与 SQL 导出都会漏掉。

### 修复

- 连接树：单击只选中，双击展开（表还会同时打开数据网格与字段层），箭头自己负责展开——此前连接、数据库、分组、分类和表的单击/双击/箭头行为各不相同。

## [0.1.26] - 2026-12-17

### 新增

- 连接树：表与视图行增加了展开箭头，展开后列出该表的字段（名称、类型、主键），按需读取，与编辑器的补全共用同一份缓存。
- SQL 编辑器：从连接树把表、视图或字段拖进编辑器，会把按方言加了引号的名称（`"public"."users"`、`[dbo].[users]`、`` `users` ``）粘贴到光标处，并且是一次可撤销的编辑。

### 变更

- 备份：容器扩展名改为 `.dbbak`，文件标识（magic）为 `DBBACKUP`。
- 连接树：过长的字段类型以省略号收尾，悬停显示完整名称。
- 界面只保留英文与简体中文两种语言。

### 修复

- 连接树：展开表的字段时因 GPUI 双重借用导致程序退出。

### 移除

- VuePress 文档站及其 Pages 工作流。
- macOS 发布通道：CI 只产出 Windows 与 Linux 安装包。
- `tools/` 下的开发脚本（假数据种子、代理实验环境与压测框架）。
