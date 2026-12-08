# M5 · GUI 模糊匹配基准（fuzzy_score 的真实成本）

> 切片目标：把「模糊模式每敲一个字符 = 全索引逐条 `fuzzy_score`」从口头推算变成**可复现的机测
> 数字**，并只在量到瓶颈时才改代码。本文记录基线、三次瓶颈判定、本轮改动与等价性证明。
>
> - 基准本体：`src/fuzzy.rs::tests::fuzzy_bench_gui_scale`（固定种子合成语料、不读磁盘、不做
>   绝对时间断言 → 能进 CI，不是 `#[ignore]` 的糊弄）
> - 一键跑：`pwsh -NoProfile -ExecutionPolicy Bypass -File scripts/bench_fuzzy.ps1`
> - 直接跑：`cargo test --release --lib fuzzy -- --nocapture`

## 1. 结论（TL;DR）

| 问题 | 结论 | 证据 |
|---|---|---|
| GUI 每敲一个字符，纯模糊打分要多久？ | 200k 合成语料端到端 **≈30–33 ms**；按 6M 条目 / 16 线程推算 **≈30–34 ms**（零命中=最坏情况） | §2 |
| 「为取 top-K 做全排序」是瓶颈吗？ | **不是**。全排序 13.6 ns/元素 vs `select_nth` 1.7 ns/元素（0.12×），而整集打分 91–160 ns/条，排序占比 <0.5%；且 GUI 结果集上限 `MAX_RESULTS = 2000`（app.rs:117、2139），排序只作用于 ≤2000 条 | §3 |
| CJK/UTF-8 路径占主导吗？ | **是**。同一查询 `xmwd`：CJK 名 378 ns/条 vs ASCII 名 81 ns/条（4.7×）；CJK 名只占语料 30%，却吃掉约 2/3 的扫描时间 | §4 |
| 要做候选预筛吗？ | 已有（`may_start_with` 只做「首字符可能出现」的必要条件）。本轮把它改成 **ASCII 字节快路径**：未命中路径 −35~46%（同进程 A/B），语义逐输入不变 | §5 §6 |
| 需要改调用方（app.rs / index.rs）吗？ | **不需要**。全部改动在 `fuzzy.rs` 内部；想再往下压（6M 零命中 34 ms → 目标 30 ms）才需要在索引扫描层加预筛，那属于调用方改动 | §7 |

## 2. 基线（2026-12-09，本机 release，corpus=200000，seed=0x5eed0f16）

`min-of-5 rounds` 取最小值（削调度抖动）；下表是**一次代表性实测**（2026-12-09 00:46 release）。
同一机器不同轮次可见 **±20% 抖动**（并发构建/负载时整体变慢），所以：**绝对时间只看趋势，跨机器
只信比例**（比例是断言对象）。

| 指标 | 实测 | 单位 |
|---|---|---|
| 单条 ascii 命中（`doc`） | 103.8 | ns/条 |
| 单条 ascii 未命中（`zzq`） | 35.0 | ns/条 |
| 单条 cjk 命中（`wd`） | 371.5 | ns/条 |
| 单条 cjk 未命中（`zzq`） | 264.6 | ns/条 |
| 单条 仅 ascii 样本（`xmwd`） | 81.0 | ns/条 |
| 单条 仅 cjk 样本（`xmwd`） | 378.3 | ns/条 |
| 整集扫描 有命中（`doc`） | 160.4 | ns/条 |
| 整集扫描 零命中（`zzq`） | 91.1 | ns/条 |
| 整集扫描 中文首字母（`xmwd`） | 154.5 | ns/条 |
| top-K 全排序 | 13.6 | ns/元素 |
| top-K `select_nth` | 1.7 | ns/元素 |
| 端到端 扫描+全排序取K（200k） | 32.8 | ms/次 |
| 端到端 扫描+选择取K（200k） | 32.2 | ms/次 |
| 整集扫描 6M 条目（16 线程推算） | 34.2 | ms/次 |

语料构成由 `i % 20` 决定（同一份代码、同一台机器可复现）：30% 长 ASCII、20% 短 ASCII、10% 含大写、
20% CJK、10% CJK+多级路径（即 CJK 名合计 30%）、10% 纯数字；约 60% 带 `F:/a/b/` 多级路径。

**怎么读这张表**：生产 GUI 的真实成本不是「一条候选多贵」，而是「全索引 × 每条候选」。按零命中
最坏情况 91 ns/条 × 6M / 16 线程 ≈ 34 ms/次按键——与上一片用 55–71 ns 推算的 20–40 ms 同量级，
**这次是机测而非推算**。

## 3. 判定一：为取 top-K 做全排序，是不是浪费？

生产代码里排序发生在 `app.rs::sort_results`（app.rs:1259-1310），输入是 `self.results`，而结果集被
`MAX_RESULTS + 1` 截断（app.rs:2139、2195），**最多 2000 条**。所以：

- 排序本身 13.6 ns/元素 × 2000 ≈ 0.03 ms，相对 33 ms 的整集打分可以忽略；
- 即使结果集放大到 10 万条，`select_nth` 也只有全排序的 0.12×（1.7 vs 13.6 ns/元素），但收益绝对值
  仍 <1 ms。

**结论：不是瓶颈，不改**（改排序还要动 app.rs，超出本切片写范围）。基准仍保留这一组数字，作为
「以后谁想动排序先看这里」的护栏。

## 4. 判定二：CJK 路径是不是占主导？

同一查询 `xmwd`（「项目文档」的拼音首字母，中文用户的高频输入）分别扫 ASCII 名与 CJK 名：

- 单条：CJK **378 ns** vs ASCII **81 ns** → **4.7×**
- CJK 名占语料 30%，按单条成本加权：`0.30×378 / (0.60×81 + 0.30×378 + 0.10×~40) ≈ 68%`

**结论：是，CJK 路径占主导。** 但这不等于「换个写法就能砍掉 68%」——真正的成本拆分是：

1. `may_start_with` 对每个汉字做一次 `HashMap<char, &str>`（SipHash）查拼音 → 5 字名字 ≈ 5 次查表；
2. 预筛通过后，CJK 候选要**生成两个 String**：`pinyin_initials` 与 `pinyin_full`（各含一次分配 +
   逐字查表），再各做一次 `contains`；
3. 未命中（占比最高的情形）也躲不开第 1 步 → CJK 未命中仍要 265 ns/条。

本切片只做了其中**语义可证**的一小块（§5）。把 1、2 都消掉（拼音表换成区间数组 O(1) 查表 +
流式 `contains` 不分配）预计能把 CJK 单条压到 ~150–200 ns，但那是另一个切片的活：需要完整的
等价证明与独立基准，本轮不改。

## 5. 判定三：整集打分要不要预筛 → 本轮唯一的生产代码改动

`may_start_with`（`src/fuzzy.rs:115`）原本对每个字符调用 `c.to_lowercase().next()`。对 ASCII 字符
这是一次多字节迭代器构造，纯属浪费：

- ASCII 的 `to_lowercase()` 恰好只产出一个字符，且等于 `to_ascii_lowercase()`；
- ASCII 不可能是 CJK，也就无需查拼音表。

改为：ASCII 字符走 `to_ascii_lowercase()` 比较后 `continue`；非 ASCII 字符**原样**走旧逻辑
（`to_lowercase()` + `is_cjk` + 拼音表）。这是 **10 行纯增量**（无删改），不引入新分支语义。

**同进程 A/B**（同一语料、新旧两实现交替、min-of-5；探针为一次性临时测试，未保留在仓库——避免
为一次对比长期养两份实现，行为等价由 §6 的测试长期守住）：

| 样本 | first | 旧口径 | 新口径 | 变化 |
|---|---|---|---|---|
| ASCII 长名 | `z` | 55.9 ns | 30.3 ns | **−46%** |
| ASCII 长名 | `d` | 35.0 ns | 22.6 ns | **−35%** |
| ASCII 长名 | `x` | 47.9 ns | 28.6 ns | **−40%** |
| 混合语料 | `z` | 59.8 ns | 44.5 ns | −26% |
| 混合语料 | `d` | 53.8 ns | 44.9 ns | −17% |
| 混合语料 | `x` | 57.1 ns | 43.7 ns | −24% |

因为 GUI 上绝大多数候选都是「未命中、预筛即返回」，这个函数几乎就是整集扫描的成本本身。改动后
零命中整集扫描为 **88–95 ns/条**（不同轮次含机器负载噪音，不作精确对照；干净的前后对照看上面的
A/B 表）。

## 6. 等价性怎么证

1. **构造性证明**：对任意 ASCII 字符 `c`，`c.to_lowercase().next() == Some(c.to_ascii_lowercase())`；
   且 `is_cjk(c)` 恒为假。所以新快路径的 `if/continue` 与旧逻辑对 ASCII 字符的判定逐个相等；非 ASCII
   字符走的是**未改动的原逻辑**。
2. **机测**：`may_start_with_fast_path_is_equivalent` 把优化前的口径复制成 `may_start_with_ref`，
   对「全部 128 个 ASCII 单字符 + 大写/全角/表外汉字（U+20000）/CJK 混合名 + 合成语料 5000 条」
   × 9 个首字符（含汉字 `项`/`文`）逐组比对 `may_start_with == may_start_with_ref`。
3. **回归**：`cargo test --release --lib` 全绿（448 passed / 0 failed / 29 ignored，含既有
   `fuzzy_score` 优先级表与 `app::fuzzy_gate_tests`），既有测试一行未改。

## 7. 没做 / 边界（需要 Lead 决策的两件）

1. **调用方级预筛**：想把「零命中按键」从 ≈30–34 ms 压到 roadmap 的 ≤30 ms 红线，需要在索引扫描层
   先按首字节/字面量砍掉候选（`index::ItemMatcher` 或 `FilePlan::Fuzzy` 的构造处），这要改
   `app.rs` 或 `index.rs`——本切片写范围禁止，**未做**。
2. **CJK 深度优化**（§4 的 1、2）：拼音表 `HashMap` → 区间数组 O(1) 查表；`pinyin_initials` /
   `pinyin_full` 改为流式 `contains`（不分配两个 String）。预估 CJK 单条 −50%，整集扫描 −25%。
   需要独立切片 + 类似 §6 的等价证明，**未做**。
3. 未改 `MAX_RESULTS`、未改排序、未改 GUI 线程模型；基准只测「纯模糊打分」，不含正则首轮与索引
   I/O，所以它是**下界**，不是端到端手感。
4. `docs/optimization/README.md` 的里程碑表还没有 M5 行（本切片写范围只到三个文件），需补一行。

## 8. 复现 / 回归

```powershell
# 一条命令：跑基准 + 打印表格 + 留档原始输出到 C:\tmp\rust-seek-fuzzy\
pwsh -NoProfile -ExecutionPolicy Bypass -File scripts/bench_fuzzy.ps1

# 与上次对照（多一列「变化%」）
pwsh -NoProfile -ExecutionPolicy Bypass -File scripts/bench_fuzzy.ps1 -Compare C:\tmp\rust-seek-fuzzy\latest.txt

# CI 里就是普通测试，红就是真红
cargo test --release --lib fuzzy
```

基准自身的三条相对断言（快慢机器都成立，不 flaky）：

- CJK 单条命中 ≤ ASCII 单条命中 × 20（实测 3.4–4.7×，留足余量）；
- `select_nth` 取 top-K ≤ 全排序 × 1.2（实测 0.12–0.17×）；
- 端到端「扫描+选择取K」≤「扫描+全排序取K」× 1.2（实测 ~0.98×）。

另有两条正确性断言：同一输入重复扫描逐条一致（确定性）；`select_nth` 的前 K 与全排序前 K 逐条
一致（选择算法没写错）。
