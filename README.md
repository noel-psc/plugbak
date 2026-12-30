# PlugBak

Plug in. Back up. Unplug.

给 Linux 电脑和偶尔接入的移动硬盘做本地备份。Rust 版提供两种任务：Kopia 系统快照和可直接浏览的资料归档。每个任务独立调度，同一目标一次只允许一个写入者。

**这是开发版，不要拿唯一副本试用。** 先用临时目录跑完一次备份和恢复，再用空白测试盘验收。Rust 版不接管旧脚本或 Python 版的配置、任务和归档格式。不要在旧仓库上试验登记或清理。

[设计与取舍](docs/design.md) · [S01–S21 安全约束与测试入口](docs/safety.md) · [术语表](GLOSSARY.md)

## 用向导生成配置

在普通用户的交互终端里运行。还没安装时，在项目目录执行：

```bash
cargo run --locked -- init
```

安装后直接运行 `plugbak init`。默认在当前目录生成 `plugbak.local.toml`。`plugbak init --config /已有目录/新配置.toml` 可以更换保存位置；`plugbak init --dry-run` 只看预览，不写文件。其他命令仍默认读取 `/etc/plugbak.toml`，本地试用时要显式传 `--config`。

1. 选择资料归档或 Kopia 快照，给任务命名。
2. 选择已有的本地目录、从设备列表选择 Btrfs 盘，或在未接盘时手动填写文件系统 UUID。只有选择列出设备时才调用 `lsblk`。请核对容量、UUID 和挂载目录；仅列出候选不代表设备健康检查已通过。多个任务可复用同一目标。
3. 资料归档先填来源根目录，再逐个指定子目录和保留方式。例如根目录填 `~`，然后输入 `Documents`，再为 `Documents/xwechat_files` 单独选择排除。Kopia 任务需要已有的本地仓库，向导只问配置文件路径和演练样本，不读取密码。
4. 选择频率。可继续添加任务，最后核对所有来源、目标与规则。回车采用建议值，`:b` 返回上一问，`:q` 或 `Ctrl+D` 取消。确认保存时默认不写入，输入 `y` 才发布文件。

配置按 `0600` 保存，不覆盖同名文件或链接。向导不创建备份目录、不挂盘、不登记、不启动任务。后续安装会将不含凭据的配置设为普通用户可读。先用 `plugbak --config plugbak.local.toml check-config` 检查，再按需登记目标。

## 不挂盘，先试一次

需要 Linux、Rust stable、OpenSSL 开发文件、pkg-config 和 rsync。使用普通用户执行以下 Bash 示例。临时目录所在的文件系统要留有至少 5% 可用空间。`directory` 模式只核对目录和标识，不提供物理设备身份、SMART 或自动挂载保证。

```bash
cargo build --locked
bin=${CARGO_TARGET_DIR:-target}/debug/plugbak
lab=$(mktemp -d)
mkdir -p "$lab/home/docs" "$lab/disk"
printf 'first version\n' > "$lab/home/docs/note"
cat > "$lab/example.toml" <<EOF
state_dir = "$lab/state"
[targets.demo]
type = "directory"
path = "$lab/disk"
id = "demo-disk"
[jobs.notes]
engine = "archive"
target = "demo"
source = "$lab/home"
rules = [{path="docs", mode="archive"}]
EOF
pb() { "$bin" --config "$lab/example.toml" "$@"; }
pb enroll demo
pb run notes
pb status notes
pb verify notes
pb history notes --json
points=("$lab/disk/PlugBak/snapshots/notes/"*)
pb restore notes "${points[0]##*/}" docs/note "$lab/recovered"
cmp "$lab/home/docs/note" "$lab/recovered"
```

`enroll` 接受目标名，`run`、`verify`、`restore`、`history` 和 `clean` 接受任务名。恢复时给出完整输出文件名，父目录须存在，已存在的文件不会被覆盖。资料归档支持单个文件或符号链接，Kopia 支持单个普通文件。

## 状态与重试

下面的命令只读本机记录，不挂盘、不启动备份。颜色跟随终端；设置 `NO_COLOR` 可关闭，重定向和 `--json` 输出不带终端控制符。

| 命令 | 用途 |
| --- | --- |
| `plugbak` | 每个任务一行，查看最近成功时间和本次结果。 |
| `plugbak status [任务名]` | 对照任务、引擎、状态、目标、挂载记录和上次记录的可用容量。窄终端优先保留状态和最近成功时间。 |
| `plugbak watch [任务名]` | 观察正在执行的任务；↑↓ 滚动，`q`、`Esc` 或 `Ctrl+C` 只关闭观察界面。无活跃任务、重定向、使用 `--once` 或 `--json` 时只返回一帧。 |
| `plugbak history [任务名]` | 按时间倒序列出本机索引，保留可复制的完整恢复点 ID。指定单个任务时 `--json` 仍按索引原顺序返回。 |
| `plugbak doctor [任务名]` | 按时间查看配置、依赖、定时器、失败、过期和上次健康检查记录。发现错误时退出码为 1，只有提醒时为 0。 |

`attempt` 表示最近一次尝试，`active` 表示能否确认记录对应的进程仍在运行。`running` 但 `active=false` 时先查中断原因。`progress` 只在观察到活跃任务时提供。扫描与校验按文件计数，传输按逻辑字节计数，包含在盘内复用的内容，速度不是硬盘的物理写入速率。总量或速率未知时不推算进度或剩余时间。阶段达到 100% 不代表数据已发布或可以拔盘。

- `run` 主动执行，若上次在提交窗口中断，先核对已有结果。本机索引不保证离线盘上的文件此刻仍可读。资料归档的主机索引丢失时，可用 `verify` 从目标盘检查最近完整版本并重建索引。
- `tick` 供定时器使用。`schedule = "daily"` 按本地日期每天一次，`"weekly"` 从上次成功的本地日期起隔 7 天执行，不固定星期几。自动计划会重试未完成事务，首次及每隔 30 天做恢复演练，Btrfs 盘另做只读 scrub。每天计划满 7 天、每周计划满 8 天没有成功备份时提醒，满 14 天升级提醒。当天首次失败尝试发送桌面通知。
- `schedule = "manual"` 时 `tick` 只读状态，不自动重试、演练或巡检；仍可手动 `run`、`verify`。省略 `schedule` 的已有任务保持每天执行。向导为目录试用建议仅手动，为 Btrfs 建议每天；选择自动计划不等于启用了定时器。
- `verify` 会实际还原样本到独立位置。资料归档还会核对该恢复点的完整清单；Kopia 会比对配置的稳定样本并执行 1% 文件抽样。抽样不证明整机可恢复。

## 空间分析

```bash
plugbak analyze --filesystem /
plugbak analyze personal --by-directory
plugbak analyze personal --json
```

`--filesystem` 只查看指定目录所在的文件系统，不需要配置，不遍历文件。先看普通用户可写的 `available_bytes`。在 Btrfs 上，已分配给块组的空间不等于已使用的空间。数据、元数据和系统组分别列出逻辑使用率与物理分配量；只有能确认容量口径一致时才显示尚未分配的字节数。内核不提供明细时会明确提示。

按任务分析需要目标已可访问。命令只借用已有挂载，不挂盘、不清理、不更新主机状态。Kopia 任务显示文件系统用量。资料归档另按校验过的清单统计普通文件：当前版与历史版（含保全区）是一种分法，唯一内容与重复内容是同一批字节的另一种分法。相同摘要和长度仅用来估计逻辑重复量，不能据此推断实际可释放空间。默认不输出文件名，只有 `--by-directory` 才列出顶层目录名。分析不读取文件内容，不能替代 `verify`。

## 资料归档和清理

`plugbak review 任务名` 要求资料盘已可访问。它会扫描来源并打开只读预览。用 ↑↓ 或 `j`/`k` 选择，`s` 在日期和过期逻辑大小之间切换，`Enter` 展开或返回，←→ 查看长路径，`q`、`Esc` 或 `Ctrl+C` 退出。浏览时不占用备份盘的锁，不能直接删除。非交互模式只输出摘要；显式 `--json` 包含路径和清理计划，分享前注意隐私。

使用[配置示例](config.example.toml)定义来源下的目录。`archive` 永久保护各版内容，`preserve` 限期保留修改历史并保护确认删除前的最后版本，`snapshot` 按天过期，`exclude` 停止采集。子目录具体规则优先。修改配置不会缩短先前已承诺的保护。最新完整恢复点不参加清理。

- 直接浏览 `PlugBak/snapshots/任务名/恢复点ID/data/`。已经退役、仍受保护的文件在 `PlugBak/preserved/任务名/恢复点ID/data/`。请复制出来编辑，勿直接修改归档。
- 程序比较内容后尝试在同一目标上使用写时复制。无法安全共享时保留独立文件，不以可写硬链接代替。去重不跨盘。资料归档为明文，清单校验用于发现意外损坏，不能抵御有权同时修改清单和数据的攻击者。
- `plugbak clean 任务名` 连接目标并预览，不执行删除。检查每个版本的保护原因、引用数和过期逻辑字节数；`estimated_reclaimable_bytes: null` 表示无法准确估算物理释放量。只有明确决定清理时才使用 `plugbak clean 任务名 --confirm 本次令牌`。来源、历史或规则变化会使旧令牌失效。
- 传输前因空间不足而失败，仍可预览和确认清理。已发布但未确认的备份会让预览暂不提供令牌，先用 `run` 核对。若同一仓库有未完成的退役事务，先对提示的任务运行 `run`，再恢复其他任务。
- 单个清单损坏时，可按 ID 恢复其他完整版本。中断后核验失败且能确认归属的发布结果会移至 `PlugBak/quarantine/任务名/恢复点ID/`。保留现场并检查磁盘与其他副本，隔离区非空时禁止自动和手动退役。
- 自动清理仅在当前可用空间低于 10% 时尝试，目标 15%。预计写入后不足 5% 则停止；无法安全回收时需要人工整理或扩容。保全区不自动二次淘汰，混合策略下部分文件可能保留得更久。

## 登记移动盘与启用定时任务

只使用可信的单设备 Btrfs 文件系统，填写实际 UUID、独立目标标识和已存在的挂载目录。私有挂载需要系统权限；借用的现有顶层挂载会保留。写入前检查 SMART 和 Btrfs 错误计数。不能确认磁盘健康时会停止，包括不支持 SMART 的 USB 桥。请自行确认设备上的所有任务和挂载均已结束，再拔盘。

系统模式需要 systemd、util-linux、btrfs-progs、smartmontools 和 rsync，桌面通知需 `notify-send`。资料归档会以 `archive_user` 身份操作。Kopia 任务需要 Kopia 0.23.1、本地文件系统仓库及至少 64 GiB 可用空间。核实仓库位于指定盘上，策略排除了备份目标、临时目录和不需要的挂载，且包含 `sample`。另存仓库密码。Kopia 自行决定快照保留，不能用 `clean` 管理。

使用向导生成的配置，或复制 `config.example.toml` 为 `plugbak.local.toml` 并填写实际值。安装脚本在复制前做离线校验，不代表设备和凭据可用。Kopia 密码仅放在对应任务的 `/etc/plugbak/任务名.env`，键为 `KOPIA_PASSWORD`，权限为 root 所有、0600。不要让两代调度任务同时管理同一目标。

下面的安装由管理员手动执行。安装脚本拒绝覆盖 `/usr/local/bin/plugbak`、`/etc/plugbak.toml` 和 `/etc/systemd/system/plugbak@.{service,timer}`，不自动挂载、登记或启用任务。物理盘登记先检查健康状态，再创建 `.plugbak-id` 和所需的归档目录。Kopia 的仓库身份另行绑定到主机上的配置文件旁（例如 `repository.config.plugbak-id`），配置目录必须可信、可写且在目标盘外。重复登记不会覆盖冲突的绑定；同一位置换仓库时应先核查来源。

```bash
cargo build --release --locked
sudo bash install.sh "${CARGO_TARGET_DIR:-target}/release/plugbak" plugbak.local.toml
sudo plugbak enroll media
sudo systemctl start plugbak@personal.service
journalctl -u plugbak@personal.service --since today
```

手动核对恢复样本后，再运行 `sudo systemctl enable --now plugbak@personal.timer`。每个实例开机五分钟后首次检查，退出十分钟后再检查。要停用，执行 `sudo systemctl disable --now plugbak@personal.timer` 并等待已启动的任务自然结束。这不会删除归档、配置或主机状态。切回旧方案前先确认没有新任务正在使用磁盘。
