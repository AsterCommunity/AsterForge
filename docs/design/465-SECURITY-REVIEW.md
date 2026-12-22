# #465 独立安全复查记录

审查对象为当前分支相对 `master` 的实现。审查代理未参与实现，采用只读代码审查，并复跑了 `aster_forge_oauth` 与 `aster_forge_crypto` 的测试。本记录不是外部合规认证，也不替代生产部署方的安全评审。

## 结论

首次审查未发现可在当前内置 Provider 流程直接触发的 **Blocker** 或 **High**。报告了接口层 Medium/Low；修复后复核未发现新 Blocker/High。剩余一个 Medium（DNS 解析型私网 SSRF）已列为上线前风险决定。

## Findings 与处置

| 严重度 | Finding | 处置 |
| --- | --- | --- |
| Medium | `ProviderMetadata` 可由调用方跨 Client 配对，可能把授权码/PKCE/Secret 发往错误 Token Endpoint，或换用恶意 JWKS | 已修复：Metadata 记录 configured issuer，所有使用入口强制精确绑定；增加跨 Client 回归测试 |
| Medium | Discovery 可把请求导向回环/私网 Endpoint | 字面 loopback、私网、link-local、CGNAT、IPv4-mapped IPv6 只有在 configured issuer 本身为本地时才允许；HTTP 仍仅 loopback。DNS 解析型绕过见下方遗留项 |
| Medium | EC/OKP 公钥是定长字节串，禁止首字节零会周期性拒绝合法 JWKS | 已修复：RSA UInt 与 EC/OKP 定长 bytes 分开解码；加入合法前导零 Ed25519 向量 |
| Low | `TokenRequest` Debug 暴露 Endpoint query；Endpoint 接受 userinfo | 已修复：拒绝 userinfo，Debug 清除 query，并增加秘密泄漏测试 |
| Medium（兼容） | 内置 OIDC 固定 Basic，无法 opt-in 只允许 Post 的 Provider | 已修复：`OidcProviderDriver::with_client_authentication` 显式固定一种方法；默认 Basic/Public 不变，失败不重试 |

## 已核对的安全性质

- JWS compact 格式、大小、严格 Base64URL、重复成员、JOSE Header 不变量；拒绝 `none`、HMAC、未知/扩展 Header。
- Signature 验证之前不解码 Payload；`VerifiedIdToken` 无公开构造器。
- 签名后校验 issuer、audience、azp、exp、iat、nbf、nonce、at_hash；EdDSA 的 at_hash 明确拒绝。
- JWKS 选择约束 `kid`、`alg`、`use`、`key_ops`、密钥族；无 `kid` 要求唯一候选；未知 `kid` 最多一次冷却刷新，失败关闭。
- Discovery/JWKS 有响应大小、数量、JSON 深度与并发边界；HTTP 不自动重定向；错误不携带 Token 或密钥文本。
- Microsoft Discovery issuer 模板放宽不作用于已签名 Issuer；租户/domain 证据只来自 `VerifiedIdToken`，邮箱保持 Unverified。

## 遗留风险

**Medium — DNS 解析型私网 SSRF。** 协议层不能控制注入的 `HttpClient` 如何解析 DNS，也无法在解析后锁定地址。恶意或失陷 Provider 返回的普通主机名仍可能解析到带可信证书的内部 HTTPS 服务。完整处置位于统一 HTTP 出站层（解析后校验并固定地址）或产品的受信私网 Endpoint 配置；上线前需明确接受或补齐。

## 未验证

- 复查时缺少独立跨实现的 JOSE 固定签名向量；后续已加入 RS256、ES256（RFC 7515 A.2/A.3）、EdDSA（RFC 8037 A.4）以及 PS256、ES384（Node.js/OpenSSL 生成）的固定向量与篡改负向测试，覆盖全部五种允许算法。真实 Provider 的端到端互操作仍未验证。
- 没有 OIDF Conformance、真实 Keycloak/Google/Entra 结果。
- 没有高并发或 Future 取消场景下 JWKS 刷新与轮换压力证据。
- TLS 证书与代理链依赖产品选定的 HTTP 后端；本轮未做企业代理/公网端到端验证。
