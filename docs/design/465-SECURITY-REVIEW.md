# #465 独立安全复查记录

审查对象为当前分支相对 `master` 的实现。审查代理未参与实现，采用只读代码审查，并复跑了 `aster_forge_oauth` 与 `aster_forge_crypto` 的测试。本记录不是外部合规认证，也不替代生产部署方的安全评审。

## 结论

阶段性审查未发现可在当前内置 Provider 流程直接触发的 **Blocker** 或 **High**。接口层 Medium/Low 已修复并复核；DNS 解析型私网 SSRF 仍是 Medium。本记录不替代最终独立安全签收。

## Findings 与处置

| 严重度 | Finding | 处置 |
| --- | --- | --- |
| Medium | `ProviderMetadata` 可由调用方跨 Client 配对，可能把授权码/PKCE/Secret 发往错误 Token Endpoint，或换用恶意 JWKS | 已修复：Metadata 记录 configured issuer，所有使用入口强制精确绑定；增加跨 Client 回归测试 |
| Medium | Discovery 可把请求导向回环/私网 Endpoint | 字面 loopback、private、link-local、CGNAT、`0/8`、documentation、benchmark、reserved、IPv4-compatible、mapped IPv6 和 NAT64 只在 configured issuer 本身为本地时允许；HTTP 仍仅 loopback。DNS 解析型绕过见遗留项 |
| Medium | EC/OKP 公钥是定长字节串，禁止首字节零会周期性拒绝合法 JWKS | 已修复：RSA UInt 与 EC/OKP 定长 bytes 分开解码；加入合法前导零 Ed25519 向量 |
| Low | `TokenRequest` Debug 暴露 Endpoint query；Endpoint 接受 userinfo | 已修复：拒绝 userinfo，Debug 清除 query，并增加秘密泄漏测试 |
| Medium（兼容） | 内置 OIDC 固定 Basic，无法 opt-in 只允许 Post 的 Provider | 已修复：`OidcProviderDriver::with_client_authentication` 显式固定一种方法；默认 Basic/Public 不变，失败不重试 |
| Medium | JWKS 缓存作用域过宽、忽略缓存控制，且大量 URI 可放大刷新 | 已修复：key 包含 configured/advertised issuer、client ID、URI；最多 64 作用域、逐出单项、全局 8 并发；`max-age` 限制 60 秒–24 小时，`no-store`/`no-cache` 不复用；取消不写冷却 |
| Medium（兼容） | Google/Microsoft Driver 从 unit struct 改为私有字段结构体破坏源码兼容 | 已修复：四个公开 Driver 保持 unit struct；配置状态由 `ConfiguredOAuth2ProviderDriver` / `ConfiguredOidcProviderDriver` 或 crate 内包装承载 |

## 已核对的安全性质

- JWS compact 格式、大小、严格 Base64URL、重复成员、JOSE Header 不变量；拒绝 `none`、HMAC、未知/扩展 Header。
- Signature 验证之前不解码 Payload；`VerifiedIdToken` 无公开构造器。
- 签名后校验 issuer、audience、azp、exp、iat、nbf、nonce、at_hash；EdDSA 的 at_hash 明确拒绝。
- JWKS 选择约束 `kid`、`alg`、`use`、`key_ops`、密钥族；无 `kid` 要求唯一候选；未知 `kid` 最多一次冷却刷新，失败关闭。
- JWKS cache key 为 configured issuer、advertised issuer、client ID 与 `jwks_uri`；64 个作用域满容逐出一项，单作用域异步锁合并刷新，全局 8 个在途抓取；TTL 使用 `std::time::Instant`。
- Discovery/JWKS 有响应大小、数量、JSON 深度与并发边界；HTTP 不自动重定向；错误不携带 Token 或密钥文本。Discovery 必须声明包含 `code` 的 `response_types_supported` 与受支持的 `subject_types_supported`。
- `VerifiedUserInfo` 只能由显式 `fetch_userinfo` 在 HTTP 200、JSON Content-Type、1 MiB 上限、严格 JSON 和 `sub` 精确匹配后创建。内置 OIDC/Google/Microsoft Driver 不隐式调用 UserInfo。
- Microsoft Discovery issuer 模板放宽不作用于已签名 Issuer；租户/domain 证据只来自 `VerifiedIdToken`，邮箱保持 Unverified。

## 遗留风险

**Medium — DNS 解析型私网 SSRF。** 协议层不能控制注入的 `HttpClient` 如何解析 DNS，也无法在解析后锁定地址。恶意或失陷 Provider 返回的普通主机名仍可能解析到带可信证书的内部 HTTPS 服务。完整处置位于统一 HTTP 出站层（解析后校验并固定地址）或产品的受信私网 Endpoint 配置；上线前需明确接受或补齐。

## 仍需人工签收

下列项目不是已关闭漏洞或通过证据：QQ 查询串 `client_secret`；Generic OAuth2 的非回环明文 HTTP 兼容；无参构造使用 `SystemClock` 的源码兼容例外（#443 与确定性注入的权衡）；DNS 解析型 SSRF；缺省 `token_type` 的 Provider 兼容策略。最终独立安全审查必须逐项接受或要求修正。

## 未验证

- 复查时缺少独立跨实现的 JOSE 固定签名向量；后续已加入 RS256、ES256（RFC 7515 A.2/A.3）、EdDSA（RFC 8037 A.4）以及 PS256、ES384（Node.js/OpenSSL 生成）的固定向量与篡改负向测试，覆盖全部五种允许算法。真实 Provider 的端到端互操作仍未验证。
- 没有 OIDF Conformance、真实 Keycloak/Google/Entra 结果。
- 已有缓存作用域、`Cache-Control`/`no-store`、并发合并、取消恢复、at_hash SHA-256、JWS/Header/Token/JWKS 边界回归；尚无生产负载下的长期压力与容量证据。
- TLS 证书与代理链依赖产品选定的 HTTP 后端；本轮未做企业代理/公网端到端验证。
