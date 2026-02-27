# Backup-Real-Matters v2

`Backup-Real-Matters` 是一个面向“真正重要文件”的轻量备份系统：

- 只关注**有修改历史**的文件（文件的修改时间不等于创建时间，意味着这个文件被修改过，包含你的创造性劳动；反之如果文件创建后无任何修改，说明这个文件很可能是不重要的文件，可随时从互联网上重新下载）
- 只关注文档等**小文件**（可配置单个备份最大文件大小）
- 支持读取每个目录下存在的`.gitignore`，自动忽略无备份价值的构建文件等
- 通过 **内容寻址存储** 自动去重，降低重复上传和存储的文件
- 提供CLI工具，支持 **按快照浏览** 和 **按文件恢复**

> 适合：文档、代码、脚本、配置等高价值小文件的持续备份。  
> 不适合：大体积媒体文件、整盘镜像备份。

---

## 解决什么问题

很多备份工具“全量思维”太重：数据量大、耗时长、成本高。  
本项目聚焦一个更实用的目标：

- 只备份你最关心、最常变更、体积较小的文件
- 尽量减少重复数据上传
- 能快速回到某个历史版本

---

## 核心特性

- **小文件优先**：支持 `max_file_size_bytes`，默认 `1048576`（1 MiB）
- **内容去重**：文件按 SHA-256 哈希去重，远端只保留一份对象
- **快照索引**：SQLite + SeaORM 记录“某次快照中某路径对应哪个对象”
- **远端存储**：将缺失对象打成单个 `tar.gz` 后一次上传到远端 `objects/` 目录
- **索引异地副本**：每次 `run`/`gc` 后将本地 `index.db` 压缩上传到远端 `db/index.db`
- **GC 清理**：按“每路径保留版本数 + 陈旧策略”自动清理历史映射与孤儿对象
- **文件恢复**：支持“最新版本恢复”或“指定快照恢复”

---

## 架构概览

- `backup-real-matters-core`：核心引擎（配置、扫描、哈希、数据库、远端同步、GC、恢复）
- `backup-real-matters-cli`：命令行入口（定时任务、运维脚本友好）

数据流（简化）：

1. 扫描目录（按 ignore 规则 + 文件大小上限）
2. 对候选文件计算 SHA-256
3. 将缺失对象打成单个 `tar.gz` 上传到远端后再解包落盘
4. 写入快照映射到本地 SQLite
5. 可选执行 GC
6. 将最新 `index.db` 备份到远端 `db/`（仅做灾备副本）

---

## 环境要求

- Rust（建议 stable）
- 可用的 `ssh` / `scp` 客户端
- 本机需有 `tar`（用于生成批量上传 `tar.gz`）
- 远端主机需有 `tar`（用于解包批量上传的 `tar.gz`）
- 一台可 SSH 访问的远端主机（或本机 SSH）

---

## 5 分钟快速开始（CLI）

### 0) 安装 CLI（推荐）

先安装命令行工具，后续可直接使用 `backup-real-matters-cli` 命令：

```bash
cargo install --git git@github.com:MrAMS/Backup-Real-Matters-v2.git backup-real-matters-cli
```

如果你已经在本地 clone 了仓库，也可以直接从本地源码安装：

```bash
cargo install --path backup-real-matters-cli
```

更新到最新版本时可加 `--force` 重新安装。

### 1) 初始化配置

```bash
backup-real-matters-cli init
```

默认生成目录：`~/.config/backup-real-matters`

### 2) 编辑配置

```bash
$EDITOR ~/.config/backup-real-matters/dirs.conf
$EDITOR ~/.config/backup-real-matters/server.conf
$EDITOR ~/.config/backup-real-matters/ignores.conf
```

### 3) 执行首次备份

```bash
backup-real-matters-cli run
```

运行时会输出相对上一快照的 `added/deleted/modified` 文件清单。

如需先看“相对最新快照会新增/删除/修改哪些文件”：

```bash
backup-real-matters-cli run --dry
```

### 4) 查看快照

```bash
backup-real-matters-cli snapshots --limit 20
backup-real-matters-cli files 1
```

### 5) 恢复文件

```bash
# 恢复最近一次版本
backup-real-matters-cli restore /abs/path/to/file

# 恢复指定快照版本
backup-real-matters-cli restore /abs/path/to/file --snapshot-id 12

# 恢复到新位置
backup-real-matters-cli restore /abs/path/to/file --output /tmp/recovered.txt --overwrite
```

---

## 配置文件详解

默认配置目录：`~/.config/backup-real-matters`

### `dirs.conf`

每行一个要扫描的根目录（建议写绝对路径）：

```conf
/home/your_name/Documents
```

### `ignores.conf`

`.gitignore` 风格规则，例如：

```conf
node_modules/
target/
.git/
*.tmp
*.log
```

同时，扫描时会自动读取各目录中的 `.gitignore` 并应用其忽略规则（即使该目录不是 Git 仓库）。

### `server.conf`

```conf
target=user@example.com
remote_root=.backup-recent
index_db=~/.config/backup-real-matters/index.db
keep_recent_versions=5
stale_days=7
deleted_retention_days=0
max_file_size_bytes=1048576
mtime_created_equal_threshold_secs=3
```

参数说明：

- `target`：SSH 目标（必填）
- `remote_root`：远端根目录（相对路径会解析到远端 `~/...`）
- `index_db`：本地 SQLite 路径
  - 正常运行/恢复始终使用本机 `index_db`
  - 远端 `db/index.db` 仅用于“本机磁盘损坏时”的灾备兜底
- `keep_recent_versions`：每个文件路径保留最近 N 个版本
- `stale_days`：若最新版本已陈旧，收缩为仅保留 1 个版本
- `deleted_retention_days`：文件被删除后，超过 N 天将其全部历史版本从备份中彻底清零（`0` 表示禁用该策略）
- `max_file_size_bytes`：单文件大小上限（本项目默认只备份小文件）
- `mtime_created_equal_threshold_secs`：当 `|mtime-创建时间| <= N` 秒时视为“几乎相同”（默认 `3`，不回退到 `ctime`）

---

## CLI 命令总览

- `init [--force]`：初始化配置模板
- `run [--no-gc] [--notify]`：执行一次备份，并输出相对上一快照的新增/删除/修改文件列表
- `run` 过程中会输出 hashing / upload 进度（stderr）
- `run --dry`：仅预览“相对最新快照”的新增/删除/修改文件列表（不上传、不写快照、不执行 GC）
- `gc`：只执行 GC
- `snapshots [--limit N]`：列出快照（含 `added/deleted/modified`）
- `diff <snapshot_a> <snapshot_b>`：输出两个快照（A -> B）的新增/删除/修改文件明细
- `files <snapshot_id>`：列出快照内文件
- `versions <file_path> [--limit N]`：列出该文件的不同内容版本（按快照时间倒序）
- `restore <file_path> [--snapshot-id ID] [--output PATH] [--overwrite]`：恢复文件
- `install-systemd [--daily-at HH:MM] [--notify]`：安装 systemd user 每日定时任务模板
- `uninstall-systemd`：卸载 systemd user service/timer 模板

---

## Systemd 定时备份

安装“每天固定时刻运行一次”定时任务（示例：每天 03:30）：

```bash
backup-real-matters-cli install-systemd --daily-at 03:30 --notify
systemctl --user daemon-reload
systemctl --user enable --now backup-real-matters.timer
```

说明：

- 使用 `OnCalendar=*-*-* HH:MM:00` 按本地时间每天触发一次
- `Persistent=true` 已开启：如果关机错过了触发，开机后会补跑一次（只补一次）

卸载：

```bash
backup-real-matters-cli uninstall-systemd
systemctl --user daemon-reload
```

---

## 安全与边界说明

- 恢复默认**不覆盖**已存在文件，需显式 `--overwrite`
- 远端对象上传为“本地暂存 -> `tar.gz` 单文件上传 -> 远端解包 + 原子落盘”，减少小文件逐个 SSH 往返
- GC 只删除“无引用对象”
- 项目定位是“小文件重要版本备份”，非整机镜像工具

---

## 测试与质量门禁

```bash
cargo fmt --all
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

- 完整测试方案：`TEST_PLAN.md`
- SSH 端到端自动化脚本（隔离到 `/tmp`）：`e2e_watchman.sh`
- watchman 实机全流程手册：`docs/WATCHMAN_FULL_FLOW_TEST.md`

---

## 常见问题

### 1) `ssh: connect to host ... refused`

远端 SSH 服务未启动或端口不可达，请先确认远端 SSH 可用。

### 2) `恢复目标已存在`

恢复默认不覆盖，请追加 `--overwrite`。

### 3) 为什么某些文件没被备份？

重点检查三项：

- 是否命中 `ignores.conf`
- 是否超过 `max_file_size_bytes`
- 是否在扫描规则中过滤（如时间戳条件）

---

## 仓库结构

- `backup-real-matters-core/`：核心库
- `backup-real-matters-cli/`：CLI
- `backup-real-matters-cli/systemd/`：systemd 模板
- `examples/config/`：示例配置
- `TEST_PLAN.md`：完整测试方案

---

## 当前状态

已完成：

- 核心数据库与实体（`objects/snapshots/snapshot_files`）
- 扫描 + SHA-256 流式哈希 + CAS 去重上传
- 快照写入、GC 清理、恢复链路（core/cli）
- 单元测试 + 端到端 SSH 自动化脚本

待增强（后续迭代）：

- 多线程哈希/上传调度优化
- 更完善的远端异常重试策略
