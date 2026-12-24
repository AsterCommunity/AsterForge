---
title: "RFC 0002：在 Cargo 元数据中声明 crate 的测试计划"
---

| 字段 | 值 |
| --- | --- |
| 编号 | RFC 0002 |
| 状态 | 已接受（2026-12-03） |
| 日期 | 2026-12-03 |
| 跟踪 issue | [#195](https://github.com/AsterCommunity/AsterForge/issues/195) |
| 相关 | RFC 0001（#178）、#171、#166、#173、#175 |
| 修订 | 2026-12-03：第 1 阶段实现回写字段改动（`tests` 可以写 `lib`，新增 `test-args`、`examples`，`checks` 增加 `doctest`，`toolchain` 可以钉 nightly 日期，`services` 只能在 Linux 上）；未决问题 2 已解决：一个 job 对应“包 × 系统 × 工具链”，测试集作为其中的步骤；“不靠运行就能通过的一律失败”扩展到没写 `tests` 时按 feature 构建出的每个 target（#200 review）；同日：macOS 的 job 每次运行合并为每个工具链一个批处理 job；2026-12-06：回写第 3 阶段（#266、#267）：隐式的 `feature-builds` 测试集在每个 PR 上检查各 crate 关闭默认 feature、以及每个 feature 单独开启时能否编译；全量验证改由 crate 测试运行这些配置的测试，不再整个 workspace 跑一次 `cargo hack`；覆盖率的 feature 列表取自不需要服务、在 Linux 上运行测试的测试集；2026-12-07：第 2 阶段完成：`aster_forge_db` 最后三个容器测试 target（`credentialed_databases`、`forge_store_backends`、`transaction_backends`）声明为 `services` 测试集，守卫的 `UNCOVERED` 清单清空；所有阶段完成；2026-12-11（#678）：通用检查也在 MSRV 上用全部兼容 feature 跑文档测试，MSRV 上的每个文档测试步骤都检查 `compile_fail,` 后写的错误码（rustdoc 只在 nightly 构建中检查：`scripts/ci/rustdoc-error-codes.sh` 用指名该 crate 的 `RUSTC_BOOTSTRAP` 运行 rustdoc，Windows 除外）；2026-12-24：隐式 `feature-tests` 在常规 CI 与全量验证都运行，移除只编译的 `feature-builds` 与 `--full` |

## 摘要

每个 crate 在自己的 `Cargo.toml` 中用 `[[package.metadata.aster-forge.test]]` 声明 CI 测试计划：测哪些 feature 组合、在哪些操作系统上测、需要哪些数据库或 Redis 服务、哪些组合必须编译失败。互斥的 feature 用 `exclusive-features` 声明。由一个脚本（`scripts/ci/crate-test-plan.py`）读取 `cargo metadata`，生成 CI 矩阵并执行每个测试集。另有一个只读元数据的守卫：只要有按 feature 开关的 test target 没被任何测试集覆盖，CI 就失败。

这和 RFC 0001 的分层元数据，以及 #171 中"脚本自己发现、自己执行"的思路一致：**测什么写在 crate 自己的清单里，workflow 不再手写具体命令。**

## 背景：测什么写在 YAML 里，crate 自己不知道

现在给某个 crate 加专门的测试，至少涉及四处：

| 位置 | 现状 |
| --- | --- |
| `.github/workflows/rust-crate.yml` | 5 个 `if: inputs.package == '…'` 的专用步骤，feature 和 test target 都是手写的：db_migration 的表迁移测试、webdav 的 actix/axum 适配测试、metrics 的 `db` recorder 测试、db 的运行时隔离检查和 release guard。另有 `if: inputs.package != 'aster_forge_auth'`，因为 auth 的 JWT 后端互斥，跳过全 feature clippy。 |
| 7 个专用 workflow | `rust-auth.yml`（3 个系统 × 2 个 JWT 后端 × 多组 feature）、`rust-http-crypto.yml`、`rust-panic.yml`（3 个系统上的文件系统契约，顺带测 utils、tasks、test、audit）、`rust-process.yml`（3 个系统 + Miri）、`rust-xml.yml`（nightly 构建 fuzz）、`cloud-files.yml`（各平台适配，含 macOS Swift）、`template.yml`（生成服务模板）。每个都要在 `changed-crates.py` 中有一个 `has_*` 输出，并在 `rust.yml`、`check-results.py` 中登记。 |
| 4 个 feature 脚本 | `test-auth-features.sh`、`test-http-crypto-features.py`、`test-metrics-features.sh`、`test-middleware-features.sh`：手写 feature 组合，其中一些在独立的消费者 crate 中构建（避开 workspace 的 feature 合并），并检查"这个组合应该编译失败"。 |
| `rust-full.yml` | 硬编码 `--exclude aster_forge_auth`；覆盖率一步逐个写死十几个 feature。 |

后果是**新加的 feature 或 test target，只要忘了改 YAML，CI 就悄悄不测它**，没有任何东西会提醒：

- webdav 的 axum 适配测试挂在 feature 后面，CI 只跑默认 feature，一直没跑过，直到 #173 才补上；
- 数据库容器测试从来没在 CI 里跑过（#171）。第一次接上就抓到一个 MySQL 上的真 bug；
- 每加一个互斥 feature 或一个特殊组合，就要在多个 workflow 和脚本里同时改。

## 设计

### 1. 测试集声明在 crate 自己的 `Cargo.toml` 里

```toml
[package.metadata.aster-forge]
layer = "L2"
same-layer-deps = []
# 互斥的 feature 组：全 feature 检查和 cargo hack 自动避开，不再需要 --exclude
exclusive-features = [["aws-lc-rs", "rust-crypto"]]

[[package.metadata.aster-forge.test]]
name = "jwt-aws-lc-rs"
no-default-features = true
features = ["aws-lc-rs", "password", "login-backoff", "credentials"]
os = ["linux", "macos", "windows"]

[[package.metadata.aster-forge.test]]
name = "both-backends-rejected"
features = ["aws-lc-rs", "rust-crypto"]
expect = "compile-error"
```

```toml
# 数据库容器测试只是一个带 services 的测试集（取代 #171 单独的脚本）
[[package.metadata.aster-forge.test]]
name = "containers"
features = ["database-container-tests", "runtime-lease"]
services = ["postgres", "mysql"]
```

字段：

| 字段 | 含义 | 默认值 |
| --- | --- | --- |
| `name` | 测试集名，包内唯一，用在 job 名和报错里 | 必填 |
| `features` / `no-default-features` / `all-features` | 这一组的 feature 选择；`all-features` 表示"去掉互斥组之后能同时开启的全部 feature" | 默认 feature |
| `tests` | 只跑这些 test target（`--test`），`lib` 表示 `--lib`；不写表示全部 target | 全部 |
| `test-args` | 放在 `--` 之后传给测试程序的参数，例如 `["--ignored"]` 或测试名过滤 | 无 |
| `examples` | 要用 `cargo run` 执行的 example；只有 `checks` 包含 `test` 时才算覆盖 | 无 |
| `os` | `linux`、`macos`、`windows` 中的若干个 | `["linux"]` |
| `services` | `postgres`、`mysql`、`redis` 中的若干个；测试自己启动服务容器，需要 Docker，所以只能在 Linux 上运行，守卫拒绝和其他系统一起声明；服务不可用时失败，不跳过 | 无 |
| `expect` | `pass`，或 `compile-error`（这个组合必须编译失败） | `pass` |
| `isolated` | 在单独生成的消费者 crate 中构建，避开 workspace 的 feature 合并，用来发现"漏写了 feature 依赖" | `false` |
| `checks` | 这一组要跑的检查：`test`、`doctest`（`cargo test --doc`，`--all-targets` 不包含它）、`clippy`、`doc` | `test`、`clippy`、`doc` |
| `toolchain` | `stable`、`msrv`、`nightly`，或者钉住日期的 `nightly-YYYY-MM-DD` | `stable` |
| `script` | 确实无法用上面字段表达的检查（Miri、fuzz 构建、macOS Swift、平台崩溃测试），指向仓库内的脚本；它仍然登记在元数据里，能被发现、被守卫检查 | 无 |

**每个 crate 都会自动执行的通用检查不需要声明**：默认 feature 的 test 和 clippy、去掉互斥组后的全 feature clippy、MSRV check、MSRV 上去掉互斥组后的全 feature 文档测试、docs.rs rustdoc。

**在 MSRV 上运行文档测试时检查 `compile_fail` 的错误码**（#678）。正式版的 rustdoc（stable 或 MSRV）不检查 `compile_fail,` 后面写的错误码（`E0451`、`E0624` 等），只有 nightly 构建才检查；正式版对 `compile_fail` 文档测试只要编译出错就算通过，拼写错误、路径挪走也算。在 crate 的 MSRV 上跑文档测试时，运行脚本把 `scripts/ci/rustdoc-error-codes.sh` 作为 `RUSTDOC` 交给 cargo，它用指名被测 crate 的 `RUSTC_BOOTSTRAP` 运行 rustdoc，于是钉住的工具链就会检查错误码。不把它设在 cargo 命令上，因为关注 `RUSTC_BOOTSTRAP` 的构建脚本会让所有依赖重新编译。只在 MSRV 上检查，因为错误码会随版本变化（1.94 把找不到类型的 `E0412` 并进了 `E0425`）：文档测试的错误码只随 MSRV 升级而改，不随新的 stable 而改。其他工具链上的文档测试步骤，以及 Windows 上的（没有运行包装脚本的 `sh`），不检查错误码。

**有 feature 的 crate 还会运行隐式的 `feature-tests` 测试集**（#266、#267）：测试关闭默认 feature、每个 feature 单独开启（即 `cargo hack --each-feature` 构建的那些配置）以及全部兼容 feature 在一起的配置；每条配置执行 `cargo test --all-targets --no-fail-fast`，要求每个被开启 feature 构建出的 gated target 至少跑一个测试。如果某个配置开启的 feature 与默认构建或前面某个配置相同，就跳过；同时开启同一 `exclusive-features` 组里两个成员的配置也跳过。某个配置失败后其余配置照常运行，最后列出所有失败的配置。2026-12-24 起常规 PR/push CI 与全量验证都运行它，原来的只编译 `feature-builds` 集合已移除。

### 2. 一个脚本生成矩阵并执行

- `crate-test-plan.py --list [--packages …]`：读取 `cargo metadata`，输出 JSON 矩阵供 workflow 的 `strategy.matrix` 使用，每一项是“包 × 操作系统 × 工具链”，带上这一项要跑的测试集。`changed-crates.py` 只负责给出受影响的包，不再为每个 crate 输出一个 `has_*`。
- `crate-test-plan.py --run <包> <测试集>`：按声明执行 test、clippy、doc。`expect = "compile-error"` 时断言编译失败；`isolated = true` 时生成消费者 crate 再构建；`services` 不可用时直接失败。
- **不靠运行就能通过的情况一律失败**：下面任何一项一个测试都没执行，这个测试集就失败：
  - `tests` 里列出的每个 target（`lib` 也算一个）；
  - 没写 `tests` 时，这个测试集开启的 feature 能构建出的每个带 `required-features` 的测试 target，隐式的 `generic` 测试集（默认 feature）也一样；
  - 写了 `test-args` 又没写 `tests` 时，整次运行：名字过滤至少要选中一个测试。

  这样文件级 `cfg` 把整个文件编译成空、或者名字过滤只命中了 lib，都不会让 CI 一片绿（来自 #171 和 #200 的 review）。不依赖 feature 的 target 可以一个测试都不跑：example、bench、没有单元测试的 lib 都是正常的。这条在执行时检查，不放在守卫里：守卫只读元数据，而要求每个测试集都写 `tests` 会让它不再跑 `--all-targets`，覆盖反而变少。执行时按 cargo 的 `Running <源文件>` 行逐个源文件统计通过的测试，先去掉 `CARGO_TERM_COLOR=always` 带来的颜色码。
- `rust-crate-tests.yml` 是唯一的矩阵入口。超过 20 个测试集的分组保持既有分片数（测试集数量 ÷20 向上取整）；只调整首片分配。若有两个隐式集，首片只运行 `generic` 和 `feature-tests`，剩余声明集依序分配。单片超过工作流的 20 个独立步骤时改用 `--run-batch`。同一片共用一个 `target/`，前面的集失败不阻止后面的集，任一集失败则整片失败。`check-results.py` 和 ci-gate 只登记这一个入口。
- 仅当选中的 Linux job 超过 20 个时，才对其中最多 3 个测试集、未声明服务、不使用 Rust 构建缓存的 stable job 合批。额外 MSRV 版本必须一致，每批最多 4 个 job。合批只改变 runner 的分配，每个 `(包, 测试集, 操作系统, 工具链)` 组合仍独立执行一次。

### 3. 只读元数据的守卫

守卫只比较 `cargo metadata` 和测试计划，不解析 YAML、bash 或 Rust 源码（吸取 #175 证明器的教训）：

1. 每个带 `required-features` 的 test target，都必须被至少一个测试集覆盖，也就是这个测试集开启的 feature（按 feature 依赖关系展开后）满足它的 `required-features`；
2. 测试集里引用的每个 feature 都必须在这个包中存在；`exclusive-features` 里的每个 feature 也是；
3. 测试集名在包内唯一；`script` 指向的文件存在；
4. 没有声明 `services` 的测试集，不能开启 `database-container-tests` 这类需要服务的 feature（具体 feature 名单写在脚本里）。

### 4. 仍然留在 workflow 里的

- 仓库级检查：fmt、lint 属性策略、分层检查、aster-automation 合约、文档站构建；
- 服务模板生成（`template.yml`）：模板不是 workspace 里的 crate；
- 发版相关的 workflow。

## 实施步骤

0. **本 RFC 定稿**（#195）。
1. **格式、执行脚本和守卫**：每个 crate 的测试计划**完整复现现有的覆盖**（新旧两边的命令清单逐条对照，不允许变少）；删掉 `rust-crate.yml` 中的条件步骤、能用字段表达的专用 workflow 和 feature 脚本；`changed-crates.py` 的 `has_*` 输出随之删除。需要特殊步骤的（Miri、fuzz、cloud-files 的 Swift、panic 的平台测试）先作为 `script` 测试集登记。
2. **数据库容器测试**（#171）：改为 `services` 测试集；#171 中单独的发现脚本不再需要。
3. **`rust-full.yml` 和覆盖率**：定时的全量验证读取同一份测试计划，`exclusive-features` 取代 `--exclude aster_forge_auth`，覆盖率的 feature 列表由脚本计算。
   - 2026-12-24 修订：`feature-tests` 已进入常规 PR/push CI（`crate-test-plan.py --list --packages`），不再有 `--full` / `feature-builds`；全量验证仍运行每个 crate 的全部测试集。它取代整个 workspace 的 `cargo hack` feature 矩阵（它在第一个失败的 crate 处就停下，#267）及其 `--exclude aster_forge_auth`，也取代与通用检查重复的 MSRV、Clippy 和 rustdoc 步骤。
   - 覆盖率开启所有“在 Linux 上运行测试且不需要服务”的测试集用到的 feature，去掉互斥组排除的那些（`--coverage-features`）；需要服务容器的测试只在 crate 测试里运行。

**时机**：在 RFC 0001 第 2 阶段之前或同时完成。RFC 0001 第 2、3 阶段会把容器测试搬进各领域 crate；有了测试计划，搬过去的测试只需要在自己的 `Cargo.toml` 里声明，不用再改 workflow。

## 未决问题

1. **`isolated` 能否完全通用化**：现有的 http/crypto、auth 消费者脚本还会检查依赖树中"不应出现的 crate"。第 1 阶段先保留为 `script`，之后再决定是否增加一个 `forbid-deps` 之类的字段。
2. ~~**矩阵规模**~~ **已解决（2026-12-03）**：按测试集拆 job 时，全选会从 54 个涨到 134 个。改为按“包 × 系统 × 工具链”分组，命令一条不少；不引入 `os-full`，PR 上的覆盖保持不变。macOS 上每个选中的工具链合并成一个批处理 job，stable 和 MSRV 同时入选时最多占两个名额。
3. **字段命名**：上面的字段名是提案，第 1 阶段实现时可以调整，但调整要回写本 RFC。
