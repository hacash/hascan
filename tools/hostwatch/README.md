# Hascan 服务器资源监控

Linux 上使用 Python 3.6+，只依赖标准库。记录主机和进程数据，不修改节点、数据库或系统设置，不对外监听。建议在启动新 hascan 前先记录几分钟基线。把此目录放在服务器上后，在目录中执行以下命令。

```bash
python3 monitor.py --once
mkdir -p -m 700 "$HOME/.hascan-watch"
nohup python3 monitor.py --interval 10 --hours 48 --ports 8082 18082 \
  </dev/null >>"$HOME/.hascan-watch/monitor.log" 2>&1 &
```

`--ports` 可省略。两个参数依次是新 hascan 的节点 HTTP 和扫描 HTTP 端口，必须在本机回环地址可达。P2P 端口 3337 不用于 HTTP。高度查询各自超时 0.5 秒，遇到读冲突会留空。默认每 10 秒追加一行 UTC JSON 到 `~/.hascan-watch/samples.jsonl`。同一目录只允许一个采样进程，重启机器后需重新启动采样。用 `--dir` 可选独立磁盘。

日志每 8 MiB 轮换，连当前文件共 6 份。采样运行时间和保留时长不同，实际覆盖范围取决于单条大小。写入失败时改用 `/dev/shm/hascan-watch-*` 下的私有目录，最多两份各 1 MiB，具体路径查 `monitor.log` 或在重启前用 `ls -ld /dev/shm/hascan-watch-*` 查看。磁盘阻塞、进程被杀或主机失电仍可能丢失最后几条记录。已有文件不强制更改权限。日志含进程名和节点程序路径，不记录命令行或环境变量。

## 恢复后排查

```bash
python3 report.py
tail -n 5 "$HOME/.hascan-watch/samples.jsonl"
sudo journalctl -k -b --no-pager | grep -Ei 'oom|out of memory|killed process|blocked for more than|I/O error|nvme.*timeout|read-only file system|nf_conntrack.*full'
df -hT
df -i
```

报告按轮换顺序流式读取，列出极值时间、OOM 次数变化和重启。可指定日志目录以及 `--since 2027-01-01T13:00:00Z --until 2027-01-01T14:00:00Z`。若已重启且 journal 有持久化，再查 `journalctl -k -b -1`。需要提前结束时用 `cat ~/.hascan-watch/recorder.pid` 查 PID，用 `ps -p PID -o args=` 确认仍为这次采样后再执行 `kill PID`。

- 用 `mem_kb.MemAvailable`、`vm` 的换页和 OOM 增量、`psi10.memory_full` 判断压力。RSS 包含文件映射，`RssAnon` 主要反映匿名内存。进程中的 `VmHWM`、`VmSwap`、`RssAnon` 和 `RssFile` 单位均为 KiB。按路径、PID 和 start_ticks 区分新旧实例。内核日志用于确认被杀进程。
- 在可读的 cgroup v2 环境中，目标进程的 `cgroup` 还记录所在组的内存消耗、匿名页、文件缓存、脏页、限额和事件。容量单位为字节，`max` 表示本层无限额。同组进程共享这份计数，不能重复相加。`events.max` 增长说明遇到了上限，`events.oom_kill` 增长才表示组内发生了 OOM 杀进程。采样之间退出的进程可能无法读取最终事件。
- 用 `fs` 中各本地磁盘的可用 MiB 和 inode 判断空间。若空间尚足但 `io_full`、`avg_queue`、`await_ms` 和 D 状态进程一起增加，优先检查磁盘阻塞。完全不完成请求时没有 await 值，需结合 inflight 和采样间隔。进程 read_bytes、write_bytes 是累计计数，不能当作目录大小。
- 对照 `busy_pct`、`steal_pct`、`cpu_some`、`net` 下的连接跟踪容量和监听丢弃增量。没有 PSI 的内核会缺少对应字段。普通用户可能读不到其他账户的进程 I/O。单独一项峰值不能确定失联原因。
- 可选从另一台机器执行 `python3 probe.py HOST --hours 24 > probe.jsonl`。仅测试指定主机 22 端口 TCP 和 SSH 版本信息，不尝试登录。每分钟一次，会在 SSH 日志中留下未认证连接。用 UTC 时间与服务器记录及 EC2 状态检查对齐。

运行 `python3 -B -m unittest -v` 检查采样、I/O 差分、日志轮换和跨重启统计。
