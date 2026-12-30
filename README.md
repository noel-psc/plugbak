# PlugBak

Plug in. Back up. Unplug.

给偶尔接上移动硬盘的 Linux 电脑做本地备份。系统快照用 Kopia 保存，个人资料按日期归档，恢复时可以直接打开目录挑选文件。

**当前可运行的是 Python 版。** 下文的安装和恢复步骤针对这一版。Rust 版仍在设计中，计划支持任意数量的任务、按目录保留历史和跨路径去重。

- [设计与取舍](docs/design.md)：哪些内容永久保留，空间不足时怎么办，断电后如何判断备份结果。
- [安全约束与验收](docs/safety.md)：S01–S18 的故障场景、通过条件，以及当前测试尚未覆盖的风险。
- [术语表](GLOSSARY.md)：检查点和恢复点、退役和回收、内容共享和独立副本的区别。

## 当前版本

Python 版使用两块可分别接入的移动硬盘。Kopia 备份 `/`，rsync 负责资料归档。

每个任务开机五分钟后首次检查，退出十分钟后再检查。未接盘时等待，备份成功后当天不再重复挂盘。两项任务各有锁和 12 小时超时。首次运行和每隔 30 天还会抽样校验、恢复文件并执行只读 Btrfs scrub。第一次接盘请预留足够时间。

## 使用条件

- Linux、systemd、Python 3.11+、rsync、Kopia、smartmontools、btrfs-progs、util-linux、coreutils。桌面通知可选 `notify-send`。
- 两块可信的单设备 Btrfs 文件系统，挂载点分别为 `/mnt/backup` 和 `/mnt/archive`。已挂载时必须是文件系统顶层。程序核对 UUID 和盘根目录的 `.backup-dispatch-id`，只卸载自己挂上的盘。标识用于防误操作，不能鉴别恶意仿冒盘。
- root 已连接到 `/mnt/backup` 下的本地 Kopia 仓库。服务使用 `/root/.config/kopia/repository.config` 及仅 root 可读的 `/etc/kopia/backup.env`。仅 Kopia 服务读取该环境文件。请单独保存仓库密码和恢复所需配置。
- 核对 Kopia 策略，排除备份目标、临时目录、虚拟文件系统及不需要的挂载，确认需要恢复的数据和 `/etc/hostname` 在快照内。系统快照覆盖范围取决于现有策略。恢复单个文件不能验证整机可启动性。
- 资料归档以配置的普通用户运行。资料盘存储明文，硬链接可能跨日期共享同一文件，请把恢复文件复制到别处再编辑。对不可替代的资料另留异地副本。

## 安装与迁移

先运行 `python3 -B -m unittest discover -v`。新用户复制 `config.example.toml` 为 `config.local.toml`，填写用户名、源目录和两个文件系统 UUID，用 `lsblk -f` 逐一核对。配置中的目录名相对于 `source`。默认排除 `Documents/xwechat_files`。

使用旧版 `/usr/local/bin/backup-dispatch.sh` 的用户可运行 `python3 -B migrate.py` 生成本地配置。它只读取旧脚本的默认值，环境文件中的覆盖项需另行核对。不要将本机配置、仓库配置或密码提交到 Git。

以下命令由管理员在项目目录执行。安装会新增 `/usr/local/libexec/backup-dispatch/`、`/etc/backup-dispatch.toml`、`/etc/systemd/system/backup-dispatch@.service`、同名模板 timer 和 `backup-dispatch@kopia.service.d/repository.conf`，缺少挂载目录时会创建。已有安装会拒绝覆盖。旧脚本和服务文件保持原样。

```bash
sudo bash install.sh config.local.toml
```

迁移时先停旧定时器，等待已开始的任务自然结束。确认旧服务为 `inactive` 后再继续。首次安装可跳过这两行。

```bash
sudo systemctl disable --now backup-dispatch.timer
systemctl show backup-dispatch.service -p ActiveState -p Result
```

接入两块盘。以下两步会在核对过 UUID 的磁盘上创建标识文件，在资料盘创建归档目录，在主机 `/var/lib/backup-dispatch/` 保存状态。遇到不匹配的标识会停止。每步成功后再执行下一步。

```bash
sudo /usr/bin/python3 -IB /usr/local/libexec/backup-dispatch/dispatch.py kopia --enroll
sudo /usr/bin/python3 -IB /usr/local/libexec/backup-dispatch/dispatch.py archive --enroll
sudo systemctl enable --now backup-dispatch@kopia.timer backup-dispatch@archive.timer
sudo systemctl start --no-block backup-dispatch@kopia.service backup-dispatch@archive.service
```

旧盘的 `versions/` 保留原样。迁移首次归档可使用旧 `LAST-SYNC.txt` 指向的目录作为硬链接来源。PlugBak 只清理 `backup-dispatch/` 下自己发布的归档。每次归档会读取源文件计算 SHA-256，首次迁移还需要读取旧文件，比平时的增量复制慢。校验通过后，临时目录和清单一起改名为正式日期目录。断电留下的 `.partial-` 和 `.retiring-` 目录不参与恢复点选择，排查后再人工处理。

回退时停用两个新版 timer，等两个服务退出后再启用旧 timer。不要同时启用两代任务。新版的备份和状态可保留，旧程序不会读取这些状态。

```bash
sudo systemctl disable --now backup-dispatch@kopia.timer backup-dispatch@archive.timer
systemctl show backup-dispatch@kopia.service backup-dispatch@archive.service -p ActiveState
# 仅在两项均已退出，且原先安装了旧任务时执行
sudo systemctl enable --now backup-dispatch.timer
```

## 验收与恢复

每日写入前检查 SMART 和 Btrfs 设备错误计数。明确不支持 SMART 的 USB 桥接设备会留下警告，继续检查 Btrfs。磁盘健康检查失败、设备有错误计数或结果无法判定时任务停止。Kopia 创建快照前要求至少 64 GiB 可用。恢复演练会校验 1% 的文件并恢复快照中的 `/etc/hostname`，与当前主机比较。更改主机名后应留意这一项。

```bash
systemctl list-timers 'backup-dispatch@*'
journalctl -u backup-dispatch@kopia.service -u backup-dispatch@archive.service --since today
```

日志分别记录 `backup complete`、`restore drill complete` 和 `scrub complete`。未接盘会等待，服务正常退出也可能当天没有新备份。按任务和 UUID 区分的 JSON 状态中，`backup`、`drill`、`scrub` 分别记录最近成功日期。任务失败返回非零，当天首次失败尝试发送桌面通知。距上次成功或首次登记达到 7 天、14 天时各提醒一次。没有桌面会话时查看 journal。

资料盘从 `backup-dispatch/versions/日期/` 复制文件。清理旧快照前，程序将仍需保留的历史内容放进 `backup-dispatch/preserved/日期/`。Python 版按**扣除预计写入量后的剩余空间**判断是否低于 10%，低于时尝试清理至预计剩余 15%，保护最近 14 个版本和各年最后一个版本。保留独有内容会限制能释放的空间。预计写入后无法留出 5% 时需要扩容或人工整理。硬盘损坏、文件被篡改或空间不足时，先保留现场，查看失败原因。

系统盘通过 Kopia 选中相应日期的快照，恢复到新的空目录，核对文件再替换原件。建议定期在另一台机器上尝试用保存的密码连接仓库，检查关键目录并实际打开恢复文件。需要裸机恢复时，还要单独准备分区、引导和系统重建方案。
