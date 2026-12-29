# 稳定区块回执查询

Hascan 的全节点适配器从同一稳定链读取区块和回执，复用节点的主网、TEX、HVM 事件解码器。回执只记录执行后正式提交的结果。回退过程、未提交交易、调试信息和完整余额变化不在其覆盖范围内。

## 启用

**Hascan 内置的全节点默认开启全部回执采集。** 省略所有 `[receipt]` 相关分组即可使用全量默认值。独立 Fullnode 沿用原默认值。可参考 [Hascan 配置示例](../../hascan.config.ini.example) 显式列出全部采集项并启用本地查询服务。

已有配置中显式指定的 `false` 继续生效。`[receipt].enable = false` 可整体关闭采集。`[receipt.collect].core` 控制 gas、fee、gas_fee、reward、burn，单项设置优先于 `core`。

```ini
[receipt]
enable = true
open_height = 0
keep_blocks = 0

[receipt.collect]
gas = true
fee = true
gas_fee = true
reward = true
burn = true
ast = true
transfer = true
tex = true
channel = true
asset_create = true
log = true

[receipt.collect.hvm]
log = true
maincall_return = true

[receipt.collect.hacd]
mint = true
inscription = true

[hascan]
enable = true

[hascan.receipt_cache]
enable = true
max_memory_mb = 32
max_blocks = 200
ttl_seconds = 1800
max_block_kb = 4096

[hascan_server]
enable = true
listen_ip = 127.0.0.1
listen_port = 18082
```

用 `hascan --config /path/to/hascan.config.ini --print-config` 核实实际设置。节点的 `keep_blocks = 0` 关闭按高度自动淘汰。还可以按需要设置采集起点和保留窗口。

## 实时读取与缓存

- 区块和交易接口共用全节点进程内的稳定链读取器。每次查询都读取本高度的正式回执，核对稳定高度和主链哈希。命中时复用解析结果，未命中时再读取区块、校验交易数并解析事件。无需节点 HTTP 接口。声明扫描暂停或滞后不影响回执查询。
- 缓存键为高度与完整的规范化回执字节，包含块哈希、采集项、Gas 和全部事件。默认最多缓存 200 块、32 MiB，写入后 1,800 秒过期。可在 `[hascan.receipt_cache]` 中分别设置 `max_blocks` 和 `max_memory_mb`，任一上限不足时先淘汰最近最少使用的条目。
- 预算按回执字节、持有的响应数据和记录结构估算，不含容器、并发解析和 HTTP 缓冲。超过 4 MiB 的单块仍可查询，不留存。将缓存的 `enable` 设为 `false` 可关闭留存，节点采集设置独立生效。
- 同一回执的并发请求共享一次区块加载与事件解析，缺失和失败结果不留存。最多同时处理 16 个回执请求，其中最多 4 个不同的未命中加载。超过容量返回 HTTP 503。声明查询的 SQLite 连接池独立。
- 无需修改 Fullnode 或在节点维护变更标记。回执被裁剪后，新请求无法读到它，会在访问缓存前返回不可用。事件被删除后，新的回执字节无法命中旧条目。旧条目按缓存策略淘汰。分页游标与块哈希和回执内容绑定，缓存淘汰或进程重启不会改变同一内容的游标。
- 接口只提供节点仍保留的历史记录。新启用采集仅作用于后续执行。缺少历史回执时可按 [Fullnode 离线重建流程](../../../fullnode/doc/receipts.md)备份并补采，重建可能重新生成已删除日志。

## 升级

声明索引和快照格式保持不变，无需重建或重扫。请让 Explorer 连接内置全节点的 Hascan 服务。独立 `hascan-query` 只打开声明数据库，无法提供回执。旧分页链接如提示游标失效，请从第一页重新查询。

旧配置 `[hascan].receipt_rescan_from` 会提示已废弃并忽略。Hascan 不会打开、创建或删除旧 `*.receipts.sqlite3` 及其 WAL、SHM 文件。确认节点历史覆盖且无需旧版本回滚后，可以停用旧进程，单独归档或清理旧回执库及其附属文件。保留主库 `hascan.sqlite3` 和全节点数据目录。

## 读取

```sh
curl 'http://127.0.0.1:18082/v1/query/receipt/block?height=63448&limit=20'
curl 'http://127.0.0.1:18082/v1/query/receipt/transaction?height=63448&tx_index=1'
```

两个接口都可传入 64 位十六进制 `block_hash` 进行交叉校验。成功响应的 `coverage.scope` 为 `block_receipts`，覆盖仅适用于本高度返回的 `features`。`/v1/status` 的检查点只表示声明索引进度。节点 API 可用时，用 `/receipt?height=H&unit=mei` 对照块哈希、采集项、块事件和按位置排列的交易。

| 查询 | 内容 |
| --- | --- |
| `receipt/block` | `height` 必填。返回整块 `counts`、费用与 Gas、转账量、`block_events` 和逐笔摘要 `list`。列表与 `tx_count` 排除 Coinbase。默认 50 笔，`limit` 最多 200。将顶层 `next_cursor` 原样传给 `cursor`，保持同一高度和筛选。 |
| `receipt/transaction` | 必填 `height` 和 `tx_index`，0 为 Coinbase。返回 `tx_id`、同块同 ID 的全部 `positions`、`status`、已采集的 Gas、`counts`、按序 `events`。单笔执行数据超过 2 MiB 返回 413。 |

区块查询的 `event` 只筛选逐笔列表，整块汇总不变。支持 `movements`、`transfer`、`tex_directed`、`tex_escrow`、`tex_delivery`、`channel_open`、`channel_close`、`inscription_push/clean/edit/move/drop`（分别以 `inscription_` 开头）、`pushed`、`removed`、`contract_log`、`maincall_return`、`ast_if`、`ast_select`、`burn`、`gas_fee`。查询 `movements` 需要同时采集 transfer 和 TEX。

未接入回执源、高度未稳定、回执缺失或已裁剪、哈希不符、未采集指定类别分别以 HTTP 409 和 `coverage.reason` 中的 `not_projected`、`not_scanned`、`receipt_unavailable`、`hash_mismatch`、`feature_unavailable` 区分。无效参数、失效游标或交易位置越界返回 400。不能从未采集的记录推断交易失败或事件为零。

## 统计口径

- `counts` 按事件类型计数。未知事件以 `raw` 保留身份及载荷。事件的 `path` 指向动作位置，`event_index` 在交易或块级事件列表内独立编号。
- `movements` 统计已采集的标准转账、TEX 定向转移和具名交付，排除自转和托管收付。区块的 `hac_moved` 是精确 HAC 字符串，`moved_units` 按 `sat`、`hacd` 和资产 serial 记录整数单位字符串。托管只表示 owner 付入或取出，不推测对手方。
- `gas_used` 和 `gas_charged` 是 Gas 单位。`fee_paid` 是交易支付额之和，`fee_credit` 来自块级矿工入账毛额。`gas_burned` 来自 Gas 结算，`hac_burned` 仅累加 HAC 的 burn 事件，二者不能相加。
- 通道关闭保留两侧地址、锁定与结算 HAC、SAT、复用版本及以 238 为单位的利息。显示为 HAC 时移动十位小数。
- `inscription_push` 和 `inscription_clean` 是动作次数。`pushed` 按动作中的钻石数统计新增条数，动作无法解析时为 null。`removed` 是清空事件实际移除的条数。编辑、移动、删除分别计次。

## 验证

在 Hascan 仓库根目录运行。宿主测试在临时目录关闭 P2P，向本地节点提交 10 个历史区块，对照节点回执检查全部稳定高度，再验证关闭缓存、暂停声明扫描、忽略旧文件和保留窗口裁剪。

```sh
cargo test --locked --workspace --all-features
cargo test --locked --manifest-path adapters/fullnode/Cargo.toml --lib
export CARGO_TARGET_DIR="$(mktemp -d)"
for backend in leveldb redb; do
  cargo build --locked --manifest-path adapters/fullnode/Cargo.toml --no-default-features --features "$backend" --bin hascan
  python3 adapters/fullnode/tests/host.py "$CARGO_TARGET_DIR/debug/hascan"
done
```

可选离线测试使用主网高度 1 至 812542 的归档。每个高度在 `chain.bin` 中对应 32 字节哈希、4 字节大端长度和区块，在 `strict.receipts` 中对应 4 字节大端长度和 V3 回执。可通过 `HASCAN_REPLAY_FILE` 指定其他回执文件名。设置 `HASCAN_REPLAY_ALL=1` 逐块投影。若有旧版完整回执库的只读副本，可以额外导出基准并设置 `HASCAN_REPLAY_BASELINE`，逐字节比较区块与交易记录。测试不修改节点数据。

```sh
export HASCAN_REPLAY_DIR=/path/to/export HASCAN_REPLAY_ALL=1
# 可选，输出文件必须尚不存在
python3 adapters/fullnode/tests/export_receipt_baseline.py /path/to/old.receipts.sqlite3 /tmp/ref.rows
export HASCAN_REPLAY_BASELINE=/tmp/ref.rows

cargo test --locked --release --manifest-path adapters/fullnode/Cargo.toml --lib --no-default-features --features cx16rs receipts::history -- --ignored --nocapture
```

`receipt_latency` 计时包含区块与回执解码、解析、查询和 JSON 编码，原始字节预先读入内存。下列命令另测本机 HTTP 短连接和长连接，使用隔离节点提交归档前 28 块，在高度 24 对比开关缓存时的响应和耗时。

```sh
cargo build --locked --release --manifest-path adapters/fullnode/Cargo.toml --features cx16rs --bin hascan
python3 adapters/fullnode/tests/receipt_perf.py "$CARGO_TARGET_DIR/release/hascan" "$HASCAN_REPLAY_DIR/chain.bin"
```
