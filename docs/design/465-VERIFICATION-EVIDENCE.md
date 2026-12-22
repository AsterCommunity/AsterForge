# #465 实施验证记录

本文件区分实际执行、环境未满足和尚未完成的项目。PR 最终 Head 的自动化结果以 PR 检查为准；这里不把“代码存在”写成“证据通过”。

## 已执行的检查

| 检查 | 结果 |
| --- | --- |
| `cargo test -p aster_forge_crypto --all-features` | 73 个单元测试、13 个集成测试、8 个文档测试通过 |
| 独立固定签名向量 | `signature::tests::independent_fixed_vectors_verify_and_remain_tamper_sensitive`：RS256、ES256 使用 RFC 7515 Appendix A.2/A.3，EdDSA 使用 RFC 8037 Appendix A.4，PS256、ES384 使用 Node.js/OpenSSL 生成的固定向量；每种算法同时验证通过、载荷篡改拒绝和签名篡改拒绝 |
| `cargo test -p aster_forge_oauth --all-features` | 41 个测试通过 |
| `cargo test -p aster_forge_external_auth --all-features` | 103 个 lib 测试、5 个 registry 测试通过（108 passed），另有 1 个既有性能测试 ignored |
| `crate-test-plan.py --run aster_forge_oauth oauth2-only oidc-only all-features` | 通过 |
| `crate-test-plan.py --run aster_forge_external_auth providers oidc-only oauth2-only feature-consumers` | 最终通过；首次运行因本机 C 盘临时目录耗尽而 linker 失败，改用 F 盘临时目录后通过 |
| `scripts/test-http-crypto-features.py` | 初次运行通过；本轮复核在 `native-tls-vendored` consumer 解包时因本机磁盘空间不足中止，HTTP/TLS 组合已打印 PASS，crypto 段未在本轮重跑 |
| 受影响 crate 的 `clippy --all-targets --all-features -- -D warnings` | 通过 |
| `cargo deny check` | advisories、bans、licenses、sources 通过；仅出现既有的重复版本 warning |
| `bun run docs:build` | 初次通过（104 路由、65 legacy URL、38 个 crate 链接）；文末文档修订后本次 shell 无 `bun` 命令，未重跑 |
| `check-crate-layers.py`、`crate-test-plan.py --check`、`check-db-tls-selection.py`、`check-logging-deps.py`、`check-test-only-code.py`、`check-todo-markers.py` | 通过 |
| `check-public-paths.py` | 新 crate 无 finding；脚本仍报告两个本次未触碰的既有 finding：`cache/redis.rs` 的 `pending`/`byte_pending` 与 `middleware` 的 `metrics`/`metrics_auth` |

本轮新增的边界回归覆盖 JWKS 作用域、`Cache-Control` 与 `no-store`、并发抓取合并、取消恢复、`at_hash` SHA-256/JWS、JOSE Header、Token Response 与 JWKS 数量/大小上限。上述结果是已执行记录；真实 Provider、外部 Conformance 与持续 Fuzz 不能由这些单元测试替代。

## 变异验证

使用 `cargo-mutants 27.1.0` 对 `verify_at_hash` 运行两个 mutant：跳过验证与反转错误判断均被测试捕获。`claims::validate` 与 `UnverifiedIdToken::verify` 的“返回 `Default`” mutant 因内部安全类型故意不实现 `Default` 而标记为 unviable，不能算捕获。

对其余安全规则执行了逐项手工 mutant，失败测试后恢复源码并重跑正常测试：

| 规则 | 注入的失效 | 结果 |
| --- | --- | --- |
| 签名验证 | 删除 `SignatureVerifier::verify` 调用 | 被篡改签名测试杀死 |
| Issuer | 跳过 `IssuerPolicy` 比较 | 被错误 issuer 测试杀死 |
| Audience | 跳过 client ID 包含检查 | 被错误 audience 测试杀死 |
| Expiration | 跳过 `exp` 检查 | 被 ManualClock 过期边界测试杀死 |
| Nonce | 接受任意字符串 nonce | 被 nonce 不匹配测试杀死 |
| Key selection | 忽略多候选歧义 | 被无 `kid` 多密钥测试杀死 |
| UserInfo subject | 跳过与 verified subject 的比较 | 被 subject 不匹配测试杀死 |
| at_hash | `cargo-mutants` 跳过验证 / 反转错误判断 | 两者均被杀死 |

没有观察到存活的安全逻辑 mutant；上述 unviable 只说明工具无法生成可编译的“空 Verified 对象”，不代表变异被测试捕获。

## 独立复查后的修复

未参与实现的审查代理首次报告无内置流程可触发的 Blocker/High，并提出以下接口层问题；均已修复并增加回归测试：

完整范围、已核对性质与遗留项见 [`465-SECURITY-REVIEW.md`](465-SECURITY-REVIEW.md)。

| Finding | 修复 |
| --- | --- |
| `ProviderMetadata` 可被跨 Client 配对，错误地把密钥交换请求发往另一 Provider | Metadata 记录发现时的 configured issuer，`start_authorization`、`token_request`、ID Token 验证和 JWKS 检查在使用前强制绑定 |
| 非本地 HTTPS Provider 可返回回环/私网 Endpoint 指向本机服务 | 只有 configured issuer 本身是本地地址时才允许本地 Endpoint；HTTP 仍只允许 loopback；生产公网 issuer 拒绝 loopback/私网/link-local IP |
| EC/OKP JWK 的定长公钥字节被误当整数并拒绝首字节零 | RSA Base64urlUInt 与 EC/OKP 定长 Octet String 分开解码；增加合法前导零 Ed25519 密钥回归 |
| `TokenRequest` Debug 暴露 Endpoint query，Endpoint 接受 userinfo | Endpoint 拒绝 userinfo；Debug 清除 query，仅显示不含秘密的 URL |
| 通用 OIDC Driver 缺少显式 Post 认证入口 | 新增 `OidcProviderDriver::with_client_authentication`，默认保持原 Basic/Public 行为，不失败重试 |

复查仍保留一个 Medium 风险：协议层能拒绝字面回环、私网、link-local、CGNAT 和 IPv4-mapped IPv6 Endpoint，但无法控制 DNS 解析结果；恶意或失陷 Provider 的普通域名仍可能解析到带可信证书的内部 HTTPS 服务。完整修复属于统一 HTTP 出站层的“解析后校验并固定地址”策略，或产品显式信任私网 Endpoint 的配置边界。当前调用路径没有来自不可信 Endpoint 的用户可控 Token 输入；在 PR 中将其登记为上线前风险接受项，不声称已由 URL 检查消除。

## 公共 API 计数

上一轮 `public-api-count.py`（nightly-2026-04-12，base `origin/master`）结果：`aster_forge_oauth` 新增 12 struct、3 enum、1 trait、7 function、2 constant、47 inherent method；`aster_forge_crypto` 新增 3 struct、3 enum、1 function、8 inherent method；`aster_forge_external_auth` 原有类型/变体数量不变，新增 9 个 inherent method。本轮又增加 `VerifiedUserInfo`、`fetch_userinfo` 与 Configured Driver 类型，最终数字以 PR 最新 `Public API Count` CI 为准。

## 尚未完成或未执行

- **Fuzz 持续运行**：六个 target 已实现并登记 RFC 0002 `fuzz-build`（仅 Linux nightly CI 计划）。Windows 本机用 nightly 编译到链接阶段时因普通 `cargo build` 未注入 libFuzzer 入口而报 `LNK1561`；这不等于 fuzz 发现漏洞，也不能算 Linux nightly fuzz-build 通过。PR CI 必须给出最终结果。
- **OIDF Conformance**：未注册/运行。需要固定 suite 镜像 digest、客户端配置和可访问的 browser/RP 环境。
- **Keycloak、Google、Microsoft Entra ID 互操作**：未执行。环境没有测试凭据或真实 Provider 配置，也没有把模拟服务器结果冒充真实互操作。
- **产品回归**：本机没有 AsterDrive / AsterYggdrasil 工作副本。调用点结论来自设计阶段的 GitHub 只读 snapshot；候选版本发布后必须分别编译并运行两产品测试。
- **独立安全审查**：需要非实现者完成并记录到最终 commit；普通单元测试和同实现者复核不能替代。
- **QQ 查询串 secret**：仍是人工决策项。通用引擎没有复制该行为，但 QQ 专用旧协议未在缺少互操作验证时静默改写。
- **其余人工签收项**：Generic OAuth2 非回环明文 HTTP、无参构造 `SystemClock` 兼容例外（#443/设计权衡）、DNS 解析型 SSRF、缺省 `token_type` 兼容策略。它们必须由最终安全审查明确接受或要求修正，不得写成 PASS。
