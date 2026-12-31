# PlugBak

Plug in. Back up. Unplug.

给 Linux 电脑和偶尔接入的移动硬盘做本地备份。Rust 版提供两种任务：Kopia 系统快照和可直接浏览的资料归档。每个任务独立调度，同一目标一次只允许一个写入者。

**这是开发版，不要拿唯一副本试用。** 先用临时目录跑完一次备份和恢复，再用空白测试盘验收。Rust 版不接管旧脚本或 Python 版的配置、任务和归档格式。不要在旧仓库上试验登记或清理。

[设计与取舍](docs/design.md) · [S01–S21 安全约束与测试入口](docs/safety.md) · [术语表](GLOSSARY.md)

## 用 Cargo 安装

在含 `Cargo.toml` 和 `Cargo.lock` 的 Rust 源码目录中，以普通用户运行。编译需要 Rust stable、C 编译器、pkg-config 和 OpenSSL 开发文件；资料归档需要 rsync。

```bash
cargo install --locked --path .
export PATH="$HOME/.cargo/bin:$PATH"  # 默认安装位置不在 PATH 时使用
plugbak
```

Cargo 只安装当前用户的命令。未配置时也可以运行 `plugbak analyze --filesystem "$HOME"` 查看空间。普通用户在终端直接运行 `plugbak`，如果还没有 `/etc/plugbak.toml`，会看到：

```text
PlugBak  还没有系统配置

  1  快速配置，推荐常用资料目录
  2  自定义配置，归档或 Kopia 快照
  3  查看已有配置的备份状态
  4  查看主目录所在磁盘的空间

选择（:q 退出） [1] ›
```

已有系统配置时，`plugbak` 直接显示备份短报。当前目录的 `plugbak.local.toml` 不会自动加载。选 3 可查看一份可信配置的状态，不会把它安装到系统。指定 `--config`、使用 `--json` 或重定向输入输出时不会弹出欢迎菜单。

## 从 GitHub 更新

在任意目录用普通用户运行：

```bash
plugbak update
```

命令需要 Git、Cargo 和编译依赖。它显示 [官方仓库 main 分支](https://github.com/noel-psc/plugbak/tree/main) 的完整提交号和链接。这里是开发分支，不是签名发行版。核对后输入 `y`，Cargo 才会构建该提交。构建期间即使 `main` 前进，也不会换成另一个版本。当前目录的 Git 仓库和未提交的修改不会参与构建。

新程序先在临时目录接受检查，再由 Cargo 更新用户命令。只有检测到独立的系统安装时才会询问是否用 `sudo` 同步。回车默认拒绝；如果只更新了用户命令，定时任务继续使用原来的系统程序。请不要用 `sudo` 下载或编译源码。

| 命令 | 用途 |
| --- | --- |
| `plugbak update --check` | 只查看远端提交，不构建、不安装。直接从源码安装的版本可能没有记录提交号。 |
| `plugbak update --system` | 离线同步当前 Cargo 程序和内置模板。适合上次没有授权、系统任务忙或从本地源码更新的情况。 |
| `plugbak update --rollback` | 离线回退系统组件，优先恢复中断的更新。不回退 Cargo 用户命令或任何备份数据。 |

系统更新需要已安装的系统副本。备份运行时请等待任务结束再更新；无需为了更新而禁用定时器。配置、凭据、登记信息、索引和备份不参与替换。旧版 `install.sh` 安装没有收据，首次同步会先核对原有程序特征、权限和模板，再备份和接管。这不证明旧程序的来源，只应接管自己信任的安装。

系统副本保留一代回退文件，位于 `/etc/plugbak/rollback/`。如果更新中断并留下 `/etc/plugbak/update.pending/`，系统任务会停止写入。用 Cargo 副本运行 `"$HOME/.cargo/bin/plugbak" update --rollback`，先恢复这次更新前的状态。遇到校验错误时保留现场，不要手动删除安装记录或回退目录。

如果旧版本还没有 `update` 命令，先在包含新版源码的项目目录运行一次 `cargo install --locked --path .`。已有系统副本的用户随后运行 `"$HOME/.cargo/bin/plugbak" update --system`。以后只需 `plugbak update`。

## 选择来源和目标

`plugbak init --quick` 建立一个名为 `personal` 的资料归档任务，目标名为 `media`。先看推荐的来源和保留方式，再输入编号（如 `1,3`），或回车全选。推荐范围限于主目录下已有的真实目录，优先使用 XDG 设置的本地名称，不穿过符号链接或其他挂载。

| 来源 | 推荐保留方式 |
| --- | --- |
| 文档、图片 | 永久保留每一版内容 |
| 视频 | 修改历史保留 180 天，永久保留确认删除前的最后一版 |
| 音乐 | 修改历史保留 30 天，永久保留确认删除前的最后一版 |

目标必须亲自选择。已有本地目录默认仅手动备份；Btrfs 移动盘默认每天一次，仍需另行启用定时器。只有选择列出已连接设备时才运行 `lsblk`。请核对设备名、容量和 UUID，也可离线填写文件系统 UUID。设备出现在列表中不代表已通过健康检查。

输入 `c` 或运行 `plugbak init` 进入自定义配置，可指定其他目录、排除子目录、更改保留方式和频率，或添加多个任务。没有符合条件的推荐目录时也会转入自定义配置。Kopia 任务使用已有的本地仓库，向导只问配置路径和恢复演练样本，不读取密码。

`:b` 返回上一问，`:q`、`Ctrl+D` 或 `Ctrl+C` 退出。确认保存前不会写入配置。默认保存为当前目录下的 `plugbak.local.toml`（`0600`），不覆盖已有文件或链接。可以指定新路径或只预览：

```bash
plugbak init --quick --dry-run
plugbak init --config ./another.local.toml
```

## 不挂盘，试一次备份和恢复

下面的 Bash 示例只用临时目录，要求所在文件系统至少有 5% 空间可用。`directory` 模式只核对目录和标识，不提供物理设备身份、SMART 或自动挂载保证。

```bash
lab=$(mktemp -d)
mkdir -p "$lab/home/Documents" "$lab/disk"
printf 'first version\n' > "$lab/home/Documents/note"
printf '目标目录：%s\n' "$lab/disk"
HOME="$lab/home" XDG_CONFIG_HOME="$lab/home/.config" plugbak init --quick --config "$lab/try.toml"
```

回车选中 `Documents`，输入 `1` 选择本地目录，粘贴刚才打印的目标目录。接受默认状态目录，核对后输入 `y`。在同一终端继续：

```bash
pb() { plugbak --config "$lab/try.toml" "$@"; }
pb check-config
pb enroll media
pb run personal
pb verify personal
pb history personal
points=("$lab/disk/PlugBak/snapshots/personal/"*)
pb restore personal "${points[0]##*/}" Documents/note "$lab/recovered"
cmp "$lab/home/Documents/note" "$lab/recovered"
```

`cmp` 没有输出且退出码为 0 表示内容相同。`enroll` 接受目标名，其他任务命令接受任务名。恢复时给出完整输出文件名，父目录须存在，已存在的文件不会被覆盖。资料归档支持单个文件或符号链接，Kopia 支持单个普通文件。

## 状态与重试

下面的命令只读本机记录，不挂盘、不启动备份。颜色跟随终端；设置 `NO_COLOR` 可关闭，重定向和 `--json` 输出不带终端控制符。

| 命令 | 用途 |
| --- | --- |
| `plugbak` | 每个任务一行，查看最近成功时间和本次结果。 |
| `plugbak status [任务名]` | 对照任务、引擎、状态、目标、挂载记录和上次记录的可用容量。窄终端优先保留状态和最近成功时间。 |
| `plugbak watch [任务名]` | 观察正在执行的任务；↑↓ 滚动，`q`、`Esc` 或 `Ctrl+C` 只关闭观察界面。无活跃任务、重定向、使用 `--once` 或 `--json` 时只返回一帧。 |
| `plugbak history [任务名]` | 按时间倒序列出本机索引，保留可复制的完整恢复点 ID。指定单个任务时 `--json` 仍按索引原顺序返回。 |
| `plugbak doctor [任务名]` | 按时间查看配置、依赖、定时器、失败、过期和上次健康检查记录。发现错误时退出码为 1，只有提醒时为 0。 |

`attempt` 表示最近一次尝试，`active` 表示能否确认记录对应的进程仍在运行。`running` 但 `active=false` 时先查中断原因。`progress` 只在观察到活跃任务时提供。扫描与校验按文件计数，传输按逻辑字节计数，包含在盘内复用的内容，速度不是硬盘的物理写入速率。

**Btrfs 巡检也会检查盘上的旧归档。** 运行 `plugbak watch` 或 `plugbak status`，无需 `sudo` 就能看到已检查的字节数、平均速度、预计剩余时间和本次巡检耗时。总量按巡检开始时数据、元数据和系统块组的实际物理占用估算，不含预留的空闲空间。`--json` 的 `progress` 提供 `completed`、`total`、`bytes_per_second`、`eta_seconds` 和 `elapsed_seconds`。拿不到读数时不显示虚假的 0%，总量或速度未知时不估算剩余时间。进度条到头不代表检查成功或可以拔盘，仍须等最终报告和挂载释放。

- `run` 主动执行，若上次在提交窗口中断，先核对已有结果。本机索引不保证离线盘上的文件此刻仍可读。资料归档的主机索引丢失时，可用 `verify` 从目标盘检查最近完整版本并重建索引。
- `tick` 供定时器使用。`schedule = "daily"` 按本地日期每天一次，`"weekly"` 从上次成功的本地日期起隔 7 天执行，不固定星期几。自动计划会重试未完成事务，首次及每隔 30 天做恢复演练，Btrfs 盘另做只读 scrub。每天计划满 7 天、每周计划满 8 天没有成功备份时提醒，满 14 天升级提醒。当天首次失败尝试发送桌面通知。
- `schedule = "manual"` 时 `tick` 只读状态，不自动重试、演练或巡检；仍可手动 `run`、`verify`。省略 `schedule` 的已有任务保持每天执行。向导为目录试用建议仅手动，为 Btrfs 建议每天；选择自动计划不等于启用了定时器。
- `verify` 会实际还原样本到独立位置。资料归档还会核对该恢复点的完整清单；Kopia 会比对配置的稳定样本并执行 1% 文件抽样。抽样不证明整机可恢复。状态中的“演练”和“巡检”分别记录最近一次成功完成该步骤的时间。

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

只做普通用户手动目录备份时，跳过本节。系统任务使用独立的 root 程序副本，不能让系统服务直接运行用户可改写的 Cargo 程序。请先核对程序来源和配置，停止旧方案的定时及插盘触发，等待旧任务退出。

```bash
plugbak --config ./plugbak.local.toml check-config
sudo "$HOME/.cargo/bin/plugbak" install --config ./plugbak.local.toml
```

不需要保留源码目录。`install` 安装 `/usr/local/bin/plugbak`、`/etc/plugbak.toml` 和两份 systemd 模板，不覆盖现有文件，不登记设备、不启用定时器。系统配置会以 `0644` 供普通用户查询，切勿在其中保存密码。Kopia 密码另存为 `/etc/plugbak/任务名.env`，键为 `KOPIA_PASSWORD`，文件归 root 所有、权限 `0600`。离线检查不代表仓库和凭据可用。

以下以 `media` 目标和每天执行的 `personal` 任务为例。登记会检查磁盘健康，写入 `.plugbak-id` 并创建归档目录。Kopia 还会在主机配置旁写入 `repository.config.plugbak-id`，目录应可信、可写且在目标盘外。遇到身份冲突请先查明原因，不要删除标识重试。

```bash
sudo /usr/local/bin/plugbak enroll media
sudo systemctl start --no-block plugbak@personal.service
plugbak watch personal
```

`start --no-block` 返回只表示请求已提交。等 `plugbak status personal` 显示完成，再用 `plugbak doctor personal` 核对恢复演练、巡检和挂载记录。退出观察不会终止备份。亲自恢复一个样本并核对内容后，再启用自动备份：

```bash
sudo systemctl enable --now plugbak@personal.timer
```

每个实例开机五分钟后首次检查，任务退出十分钟后再检查。同一任务是否需要再次备份由它的计划决定。

## 停用、卸载与重装

**只用 Cargo 装过个人命令**：先停用自己配置的外部定时任务，再以普通用户运行 `cargo uninstall plugbak`。这不会卸载独立的系统副本。

**另外装过系统组件**：`uninstall` 默认只预览。逐一禁用已启用的定时器，等待进行中的任务自然结束。下面只列出 `personal`，其他实例也要分别处理。

```bash
/usr/local/bin/plugbak uninstall
sudo systemctl disable --now plugbak@personal.timer
systemctl list-units 'plugbak@*'
sudo /usr/local/bin/plugbak uninstall --confirm
```

确认后只移除匹配安装记录的系统程序、两份模板、`/etc/plugbak/installed.json` 和已核对的程序回退副本。有活动任务、启用的实例、组件被修改或缺少安装记录时拒绝删除。旧脚本安装的组件须先通过 `plugbak update --system` 核对并接管。

配置、Kopia 密码和仓库绑定、主机索引、设备标识、恢复点都保留。要继续使用原系统配置，重新安装个人命令后运行 `sudo "$HOME/.cargo/bin/plugbak" install`，省略 `--config`。核对任务和设备后再按需启用定时器。
