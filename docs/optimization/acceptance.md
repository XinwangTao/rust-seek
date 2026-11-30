# 验收规范（Acceptance）

> 原则：**可机测、可复跑、可对照**。任何「优化完成」必须附 `target/acceptance/<日期>/` 下的原始 JSON 与 `verify.ps1` 退出码。

## 1. 工具链

| 脚本 | 作用 | 产物 |
|---|---|---|
| `scripts/acceptance/bench_mcp.ps1` | MCP 同进程热查询（命中/零命中各 20 次，2 次预热） | `baseline-mcp.json` / `current-mcp.json` |
| `scripts/acceptance/bench_cli.ps1` | `seek.exe` 冷启动查询 5 次 | `baseline-cli.json` |
| `scripts/acceptance/verify.ps1` | 读 JSON 与阈值比对，输出 PASS/FAIL/SKIP；给 `-SeekExe <path>` 时用官方 `index::stats().load_ms`（否则退回「首次 search」代理口径并在表中标注） | 退出码 0/1 + 表格 |
| `scripts/acceptance/make_synthetic_index.ps1` | 生成 v7 合成索引（默认 600 万条，LOCALAPPDATA 隔离） | `target/synthetic/rust-seek/index-v1.bin` |
| `scripts/acceptance/bench_scale.ps1` | ≥600 万条目全表口径热查询（断言 source=index / entries 匹配） | `scale-mcp-<entries>.json` + [scale-bench.md](./scale-bench.md) |
| `scripts/acceptance/qos_interference.ps1`（M2 新建） | 并发负载干扰对照实验 | `qos-interference.json` |

固定条件：同一台机、同一索引缓存快照、GUI 写者存活（reader 模式）、`RUST_SEEK_READONLY=1`、关闭自动更新（`RUST_SEEK_NO_UPDATE=1`）。每次测量记录 exe sha256、缓存大小与 mtime。

## 2. 指标定义

- **热查询 P95**：MCP 进程内（initialize 后）对同一查询连续调用，前 2 次预热丢弃，第 3–22 次的 wall-clock 的 nearest-rank P95。命中查询 `Cargo.toml`、零命中查询随机串，均为 `roots:["C:/","D:/"]`。
- **增量刷新 P95**：`index_stats.last_refresh_us` 在 20 次「创建 1 个文件 → 等待可见」循环中的 P95；M1.4 前用 `RUST_SEEK_DEBUG` 日志代替，M1.4 后以 stats 为准。
- **冷启动 mmap**：新进程首次查询前 `index_stats.load_ms`；无 stats 时用「process start → 首个 search 响应」并注明口径差异。
- **写盘放大**：`publish_bytes` 累计 + 进程 `IO Write Bytes` 差分。
- **RSS**：`Get-Process WorkingSet64` 采样中位数。

## 3. 里程碑出口条件（gate）

### M1
- [ ] `cargo test --lib` 全绿（新增单测 ≥ 20 条覆盖 Delta/墓碑/盘根/倒排/兼容/stats）
- [ ] 热查询 P95 ≤ 30 ms、零命中 P95 ≤ 30 ms —— **必须在 ≥600 万条目合成索引口径上测**（288 万真实索引已 PASS，仅作「不回退 >10%」护栏，见 baseline.md §7）
- [ ] `index_stats.load_ms` ≤ 50 ms（官方字段；首次 search 代理口径不算）——**注意**：该指标强依赖页缓存，实测同一缓存 39–108 ms（见 M1-progress §11）；T1.1g「写者可信标志 + 后台哈希校验」落地后应稳定在 10 ms 量级
- [ ] 规模化口径：`load_ms ≤ 9 ms / 100 MB 缓存`（T1.1g 后应远低于此）
- [ ] 增量刷新 P95 ≤ 15 ms；`load_ms` ≤ 50 ms
- [ ] 1000 次变更写盘 ≤ 20 MB；reader 1 s 内可见新文件
- [ ] 5000 文件合成树：索引结果 == 遍历结果（0 差异）
- [ ] 峰值 RSS 增量 ≤ 80 MB
- [ ] **写者常驻开销**：无新增文件时 CPU ≤ 2%；活跃使用时 publish_bytes 增量 ≤ 5 MB/min（当前实测 460 MB/2 min，见 baseline.md §11）
- [ ] stats 能区分「刷新 / 发布 / 全盘巡」三类开销（last_refresh_us、publish_bytes、full_scans）

### M2
- [ ] 状态机单测全绿；`QOS_FORCE` 回退可用
- [ ] 并发编译耗时增幅 ≤ 3%；rust-seek CPU ≤ 2%
- [ ] 高负载 3 s 内降档、恢复后 10 s 内升档
- [ ] 空闲 30 s 内完成积压合并
- [ ] 分块发布在 Freeze 暂停后缓存可正常载入（校验 MAGIC + 单测）

### M3
- [ ] 6 个 MCP 工具 schema 校验 100%；异常输入返回标准 JSON-RPC 错误且进程不崩
- [ ] compact 输出较默认字节数 −45% 以上且信息无损（路径可还原）
- [ ] `max_output_chars` 硬截断 + `next_cursor` 续查可用
- [ ] 只读工具零写盘（`publish_bytes` 不增）
- [ ] `--install-mcp --dry-run` 输出合法配置片段

### M4
- [ ] **隐藏态空闲 CPU：GUI 隐藏且无输入 60 s，主线程 CPU ≤ 2%（当前实测 97.5%，见 M4-idle-cpu-finding.md）**
- [ ] UI 单帧 ≤ 16 ms（帧计时埋点采样 60 s，P95）
- [ ] 纯键盘完成「呼出→输入→预览→打开/复制」；Esc 关闭
- [ ] 拼音首字母/路径缩写用例表 100% 命中，且不与正则/语法冲突
- [ ] 核心排序（Frecency）与匹配逻辑单测全绿
- [ ] 三档预设与 M2 档位映射一致（stats.qos_level 随预设变化）

## 4. 回归红线（任何迭代都不得突破）

0. **零命中查询 P95 必须 ≤ 30 ms**：零命中是唯一必须扫全表的路径，任何 overlay/journal 回放都不许挂在它上面无限增长。部署后必须用「真实写者 + 累积 10 分钟以上 delta」复测，隔离实例（干净缓存）不算数。

1. 结果一致性：索引路径与遍历路径在合成树上 0 差异；目录、隐藏项、剪枝规则一致。
2. 零假阴性：新建文件 1 s 内可被索引路径命中；索引不可用时自动回退遍历。
3. 只读不写：MCP/CLI 进程不得写缓存目录。
4. 崩溃安全：缓存发布原子（临时文件 + rename），`MAGIC`/字节布局变更必须有编译期断言。
5. 性能回退：任一北极星指标较上一版本回退 > 10% 即阻塞合并。

## 5. 证据留存

```
target/acceptance/<YYYY-MM-DD>/
  baseline-mcp.json      # 改动前
  current-mcp.json       # 改动后
  baseline-cli.json
  verify.txt             # verify.ps1 输出
  exe-sha256.txt         # 新旧二进制
  env.txt                # 机器/缓存/进程快照
```

Obsidian 归档只记结论与数字，原始数据留仓库 `target/`（不进库）。
