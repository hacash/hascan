# 稳定对象履历与裁剪

集成版 Hascan 默认把稳定区块的 HACD 履历与发行资产分析写入 `data_dir/objects-v3/`。首次启动从节点可用回执构建。原始区块及回执仍由 Fullnode 管理，声明历史仍用原来的 SQLite 库。独立的 hascan-query 不提供这两项查询。

## 升级与回执库变更

检查点格式为 `HACOBJ04`，沿用 `objects-v3` 目录与文件预算。旧版检查点未记录回执版本，首次升级时会在原目录清理旧派生文件，从节点仍保留的回执重建一次。升级前检查节点保留范围，已从节点删除的历史无法从旧检查点迁移。正常重启只验证压缩索引和锚点，不重读历史回执。

回执库持久保存一个 16 字节的版本标记。正常追加高度、前缀裁剪和重启保留该标记。新建回执库、离线重建、覆盖历史行或截去尾部会更换标记。标记与历史改写在同一批写入中更新。索引恢复和稳定扫描均校验标记，版本不同时重建。若在服务运行中改写旧回执，HTTP 查询在下一次稳定扫描更新前返回 busy。前缀裁剪使用节点实际裁剪线与配置窗口中的较大值，无需更换版本。请使用支持该标记的节点管理工具改写历史，直接编辑数据库文件无法保证同步。

## 压缩页和检查点

每个不可变分段保存按时间排列的事件页和按对象排序的引用页。事件列分开编码，保留 32 字节交易哈希、时间、位置、类型、地址、金额和铭文操作参数。地址使用页内字典。批量转账共用一条事件，引用列表去重后按序号差分编码。每页独立使用 Zstd，事件页最多 384 行，引用页最多 1024 条，单页解压上限 64 KiB。查询逆序读命中的页，使用共享 LRU，避免全量展开。

`current` 包含版本、创世哈希、稳定高度及哈希、两套保留策略、裁剪线、缺口、分段目录、未封页事件、持仓快照和待核验地址。普通跟块时每轮扫描结束提交。[批量追赶](../catchup/README.md)时合并多次发布，按块数、时间和裁剪策略提前提交，空闲及正常退出时补齐尾段。新分段和 `current.new` 同步后才原子替换 `current`，然后删除旧段。独占锁避免多个进程写入同一目录。进程异常退出时，未提交的临时文件和孤立段在下次启动清理。

启动时检查目录、稳定锚点和每个压缩页的 CRC32。会顺序读取压缩文件，保持事件页压缩状态。同高恢复无需读历史回执，落后时从检查点下一高度补扫。收紧历史的窗口、条数、逻辑字节数或提高永久裁剪线，可以沿用检查点。放宽保留、切换历史类型、修改持仓上限、磁盘或增量预算、链不匹配、缺页或损坏会从可用回执重建。普通 I/O 错误保留现场并报错。查询中发现坏页返回 storage_error。停机后可移走整个 objects-v3 目录以强制重建，节点已删掉的历史无法补回。

| [hascan.object_cache] | 默认值 | 含义 |
| --- | ---: | --- |
| disable | false | true 退回临时内存投影，重启会重新扫描。宿主内存模式也走临时投影 |
| max_disk_bytes | 16777216 | 1 MiB 至 1 GiB。包含分段、当前及临时检查点，单文件按 4096 字节向上取整。预算只覆盖对象缓存文件，不含文件系统元数据、节点库、声明库和备份 |
| max_cache_bytes | 2097152 | 0 至 64 MiB，限制共享解压页，按原始页长加每页 192 字节计费。0 使用实现上限 |
| max_pending_bytes | 524288 | 未封页事件逻辑预算，16 至 512 KiB，至多为磁盘预算的四分之一 |
| checkpoint_interval | 16384 | 长批次内的额外提交间隔，单位为稳定区块，必须为正数 |
| compression_level | 9 | 事件和引用页为 1 至 9，频繁替换的检查点固定使用 3 |

磁盘写入前先预留新旧两份检查点的空间。触及磁盘、512 个分段或 6144 页目录上限时，按结束高度从最旧分段开始回收，相关类别的覆盖范围变为 partial。逻辑截止线穿过分段时立即隐藏过期行，分段内所有记录都过期后删除文件。每条历史的单块暂存另限一份增量预算。单类单块超额时整块裁剪至该高度。若两类各自可容纳但合计超额，裁剪较大的一类。资产仍收集持仓候选。

以上额度分别约束缓存、增量和文件。进程 RSS 还包括宿主、分配器、持仓、读写缓冲、压缩工作区和并发响应。查询服务最多 4 个并发对象读取。关闭持久化后不再使用这些分页预算，改由两类逻辑限制约束内存索引。已有缓存文件会保留。

## 如何选择保留范围

[示例配置](../../hascan.config.ini.example)中两套规则独立生效。以下是默认值。

| INI 项 | hascan.diamond_history | hascan.asset_history | 含义 |
| --- | ---: | ---: | --- |
| enable | false | false | 显式开启本类投影，开启资产历史后才能分析持仓 |
| keep_blocks | 0 | 0 | 正整数 N 保留最后 N 个稳定高度，0 不额外限制高度窗 |
| prune_through | 0 | 0 | 永久配置的手动截止高度，含该高度 |
| max_events | 400000 | 50000 | 保留事件条数，0 不额外限制 |
| max_bytes | 67108864 | 8388608 | 保留逻辑载荷字节上限，0 不额外限制 |

容量设为 0 时不施加用户上限，磁盘、缓存和暂存仍受实现上限约束。各条规则取交集。超过限制从最老的块开始整块移除，包括批量事件的全部反向引用。单个块超过预算时，该块也会被舍弃。逻辑字节统计包含二进制行、键及 32 位引用，容器空位、树节点、临时解码、查询和持仓单独占用内存。进程 RSS 需要留余量。空块推进时也会滚动。节点配置的回执保留窗构成额外上限。

- 需要最大覆盖时使用默认值，并确认节点有完整的稳定回执。默认预算也可能触发裁剪。
- 仅关心最近活动时可将两套 keep_blocks 分别设为 100000 和 20000。按块计量，不能等同于自然日。
- `[hascan.holders]` 中的 `max_pairs = 0` 表示不额外限制。该项默认 100000，限制候选地址与序号组合数，也限制资产目录数。在持久模式有效上限为配置值、4096 和 max_disk_bytes / 1024 的最小值。超限时受影响资产的 candidate_limit 为 true，停止发布该资产的完整榜。
- 两类历史均要求采集 `transfer`、`tex`、`burn`。钻石还需 `hacd.mint` 和 `hacd.inscription`，资产还需 `asset_create`。
- 两套 enable 都为 false 时跳过新增扫描。暂停扫描期间不会从 SQLite 快照恢复对象履历。

临时裁剪只操作当前进程中的历史明细。分页模式用临时截止线即时过滤、更新可见计数，不删除持久记录。该接口限本机管理使用，反向代理应屏蔽管理路由。运行时请将示例高度替换为已索引的正高度，scope 可选 asset 或 diamond。

```sh
curl -X POST -H 'X-Hascan-Confirm: prune' \
  'http://127.0.0.1:18082/v1/hascan/prune?scope=asset&through=700000'
```

结果中 persistent 为 false。要跨重启保留相同截止线，在对应 INI 段设置 prune_through。放宽上限需要重启才会重新读取旧记录。无论何种操作，都不能恢复节点已删除或从未采集的回执。

## 查询和口径

```text
GET /v1/query/diamond/history?name=XXITVK&limit=25
GET /v1/query/asset/analysis?serial=1025&limit=25
```

按高度、交易位置、事件序号倒序，默认 25，最大 100。下一页追加 cursor，值取上一页的 next_cursor。游标位置被移除后返回 409，重新从首页读取。查询可按需读取本地压缩页，不访问链上原始回执。重建或裁剪占有写锁时返回 busy，尚无稳定高度时返回 not_scanned。接口返回当前索引高度和哈希，可能落后于节点最新高度。

- coverage.complete_from_height 为最近连续覆盖起点，null 表示末端没有连续完整区间。pruned_through 和 last_gap 分别记录已裁剪高度和最后一个缺失或特征不全的高度。coverage.retained_rows 和 retained_bytes 是全类别口径，total 和 transfers 是当前对象在全部可见页的口径。partial 的空页不能证明从未发生过交易。
- 钻石铸造 from 是交易主付款地址，to 是接收人。转手仅计非自转的具名转移、TEX 定向与交付。托管数量无所有权含义。移动铭文在源钻和目标钻均可查。held_blocks、held_seconds 分别以实际高度与区块时间计算，截止下次转手或稳定高度，遇到缺口和持有断点保守留空。稳定履历可能晚于钻石页当前属主。
- 流水按 serial 隔离，金额、合计与差额用十进制整数字符串，单位为资产最小单位。active_addresses 对可见非发行事件地址去重。持久模式单次查询超过 4096 个不同地址时返回 null 和 active_address_limit=true，避免按流水量无限分配内存。volume 仅计非自转的直接转移与交付，托管、销毁单列。相关资产限已知同发行者的前 100 种。
- 发行者及成交双方、TEX 托管方和销毁方提供候选地址。稳定批次结束按序号和地址去重，从同一稳定状态读取余额，归零删除。若追块期间丢失了候选且核验后有空位，按余额键前缀流式读取该高度的稳定状态以补齐持仓。过程中不保留第二份地址列表。真实持仓超过上限时保持降级，释放名额后再尝试补齐。缺采恢复时重新核对已知持仓。持仓不会因历史明细裁剪而删除，但重启时历史缺采可能导致找不到候选人。持仓合计与发行量不一致、包含未解释销毁、候选超限或没有同高状态时不发布完整榜。差额不自动归因为销毁。前十和前百按余额降序，比例按发行量计算并截断到百分数后四位。

## 回归

```sh
cargo test --locked --manifest-path adapters/fullnode/Cargo.toml --lib
HASCAN_REPLAY_DIR=/path/to/archive cargo test --locked \
  --manifest-path adapters/fullnode/Cargo.toml --lib --no-default-features \
  --release objects_mainnet -- --ignored --nocapture
```

离线用例读取 chain.bin、strict.receipts、strict.812542.bin。可选的 HASCAN_OBJECT_SAMPLE 将两次查询响应写入指定的测试输出文件。正式运行不生成此文件。

压缩回放使用一份独立空目录，第二次运行无需原始样本。可在第一次运行时设 HASCAN_OBJECT_SPLIT=1 模拟最后 100 个块前重启，HASCAN_OBJECT_AUDIT=1 逐段比对全部事件与引用。HASCAN_TEST_DISK 可覆盖磁盘字节预算。HASCAN_OBJECT_BASELINE 可指向同一高度历史接口的两份 JSON 基准响应组成的数组。

```sh
export HASCAN_OBJECT_DIR="$(mktemp -d)"
HASCAN_REPLAY_DIR=/path/to/archive cargo test --locked \
  --manifest-path adapters/fullnode/Cargo.toml --lib --no-default-features \
  --release paged_mainnet -- --ignored --nocapture
cargo test --locked --manifest-path adapters/fullnode/Cargo.toml \
  --lib --no-default-features --release paged_mainnet -- --ignored --nocapture
```
