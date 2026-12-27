---
title: "aster_forge_webdav"
---

> API 参考：[docs.rs/aster_forge_webdav](https://docs.rs/aster_forge_webdav)。docs.rs 按已发布版本生成，启用的 feature 见该 crate 的 `[package.metadata.docs.rs]`。

`aster_forge_webdav` 是 Aster 产品共用的 WebDAV 协议边界。它负责把 HTTP/WebDAV 输入解析为强类型请求，校验路径、`Depth`、`Destination`、`If`、ETag 和日期条件，并定义协议响应、产品 backend port 与操作事件。

这个 crate 不拥有产品文件业务。认证账号、workspace scope、权限、ORM entity、存储策略、quota、版本落库和审计展示仍然留在产品仓库。

流式 Multi-Status 可通过 `DavCancellationToken` 和
`multistatus_stream_response_with_cancellation` 把 transport body drop 传播给产品 backend。
Forge 负责共享 cancellation 生命周期；产品负责选择执行时间上限，并在目录分页、属性、锁和
repository await 边界检查同一个 token。

## Cargo 接入

```toml
[dependencies]
aster_forge_webdav = { git = "https://github.com/AsterCommunity/AsterForge", features = ["actix"] }
```

默认 feature 只包含 transport-neutral 协议内核。Actix 产品启用 `actix`，使用 `aster_forge_webdav::transport::actix` 完成请求和响应类型转换；Axum 产品启用 `axum`，使用 `aster_forge_webdav::transport::axum` 提供同一组 transport 转换函数：`request_head`/`request_target` 解析请求头和 mount-relative 目标，`convert_header_map` 转换请求头，`prepare_request_body` 按方法的 `DavBodyPolicy` 收集有界请求体并返回 `DavPreparedBody`（`None`/`Xml`/`Bytes`，带 `xml()`/`bytes()`），`ensure_empty_body`/`collect_bounded_body`/`body_stream` 是 body 边界原语，`into_response` 把 `DavResponse` 写回框架响应，`protocol_error_response` 输出协议错误响应。两个 adapter 只做类型转换和 body 边界执行，不持有产品路由、认证、workspace scope 或存储语义；其余协议判断（method gate、capability/conditional 错误响应等）由调用方组合 transport-neutral 的 `wire::response` / `methods::conditional` 函数与 `into_response`。

请求的 origin（用来判断绝对 `Destination` 和 `If` 里的 tagged URI 是不是本服务器，RFC 4918 §10.3、§10.4）在两个 adapter 里规则相同：`request_head(request, mount_path, origin, propfind_depth)` / `request_target(..)` 的 `origin: Option<&DavRequestOrigin>` 是产品配置的 origin，启动时用 `"https://dav.example".parse()` 解析一次（反向代理后面的产品必须配置公开 origin；有多个公开 origin 的产品按请求自己选一个配置过的）。没有配置时用请求自己的目标 authority：HTTP/2 的 `:authority` 或 absolute-form 目标，否则是唯一的 `Host`（[RFC 9110 §7.2](https://www.rfc-editor.org/rfc/rfc9110#section-7.2)；没有 `Host`、有两个或格式非法都回 400，[RFC 9112 §3.2](https://www.rfc-editor.org/rfc/rfc9112#section-3.2)）。scheme 取目标里的，否则看连接（Actix 能报告 TLS listener，Axum 不能，所以 Axum 下的 HTTP/1.1 是 `http`），否则是 `http`。`Forwarded` 和 `X-Forwarded-*` 永远不读：客户端可以伪造它们，信不信任它们属于配置（[RFC 7239 §8](https://www.rfc-editor.org/rfc/rfc7239#section-8)），也就是第一条规则。两个 adapter 输出响应时都会保留每一行 header（重复的也保留，按顺序）；框架承载不了的 header 回 500，不会悄悄丢掉。同一套测试（`tests/transport.rs`）让每个用例分别跑两个 adapter。

每个公开项只有一个路径，按领域模块组织，crate 根不做平铺 re-export：`wire::{request, headers, response, xml, xml::response, multistatus}` 是线上格式，`methods::{put, patch, lock, mutation, property, deltav, traversal, conditional, resource}` 是各方法的规划与响应组装，`discovery::{capability, extension, preference}` 是能力发现，`ports::{backend, credential}` 是产品实现或提供的契约，`observe` 是产品上报一次已完成操作时用的值类型（Forge 不发事件），`path` 是各组共用的规范路径，`transport::{actix, axum}` 是可选的框架适配。

## 能力声明与响应快照

产品通过 `DavCapabilityProvider` 提供类型化能力声明，并由 associated profile 声明编译期能力上限。每个 RFC 扩展都有独立 support trait 和 marker；选择 marker 但遗漏对应 impl 会直接编译失败：

```rust
use aster_forge_webdav::dav_capability_profile;
use aster_forge_webdav::discovery::capability::{
    DavClass3Profile, DavCollectionSyncExtension, DavQuotaExtension,
};

type ProductWebDavProfile = dav_capability_profile!(
    DavClass3Profile;
    DavQuotaExtension,
    DavCollectionSyncExtension,
);
```

DeltaV 不再压缩成一个 `versioning` 布尔值。`version-control`、`checkout-in-place`、
`version-history`、`workspace`、`update`、`label`、`working-resource`、`merge`、`baseline`、
`activity` 和 `version-controlled-collection` 是独立 package。marker 会把 RFC prerequisite
加入静态 profile；例如 `DavWorkspaceExtension` 同时要求并包含 version-control、
checkout-in-place 和 version-history。运行时 declaration 仍必须显式投影当前目标真正启用的完整
package 集，且不能超过静态上限。

core `version-control` declaration 还必须提供 `DavVersioningCapabilities`，用
`DavVersioningState::{Versionable, CheckedIn, CheckedOut, Version}` 明确当前目标，而不是从
entity、URL 或 method 集反推。`DavAutoVersion` 描述 checked-in mutation 的 checkout/checkin
副作用并覆盖 `checkout-checkin`、`checkout-unlocked-checkin`、`checkout` 和 `locked-checkout`；
`write_locked` 与 `auto_checkout_lock` 分别表达当前 DAV 写锁状态、当前 checkout 是否由该写锁关联的
自动 checkout 产生；`write_locked` 只能在启用 Class 2 锁能力时声明。`allow_version_delete`
只表达服务器是否采用 RFC 3253 可选的 version DELETE
行为，非 version target 携带该 policy 会被 planner 拒绝。
`plan_capabilities` 用这些 facts 同时裁剪 method support、`supported-live-property-set` 和
`supported-report-set`：versionable resource 只开放 `expand-property`，checked-in/out 和 immutable
version 才开放 `version-tree`，immutable version 不开放 `VERSION-CONTROL`。
`supported-report-set` 和 `supported-live-property-set` 只列出 snapshot 实际放行的 report 与 live
property（RFC 3253 §3.1.4、§3.1.5），package descriptor 中被当前状态裁掉的项不会出现。
`supportedlock` 由 snapshot 的锁能力决定（RFC 4918 §15.10），读取它不要求产品提供 lock 记录；
`supported_methods()` 是允许的方法加上已广告 package 在当前状态下定义的方法，`Allow` 只渲染
`methods()`。

typed catalog 还包含 WebDAV ACL（[RFC 3744](https://www.rfc-editor.org/rfc/rfc3744.html)）、
SEARCH（[RFC 5323](https://www.rfc-editor.org/rfc/rfc5323.html)）、Quota（[RFC 4331](https://www.rfc-editor.org/rfc/rfc4331.html)）、
Collection Sync（[RFC 6578](https://www.rfc-editor.org/rfc/rfc6578.html)）、Extended MKCOL（[RFC 5689](https://www.rfc-editor.org/rfc/rfc5689.html)）、
Current Principal（[RFC 5397](https://www.rfc-editor.org/rfc/rfc5397.html)）、Ordered Collections（[RFC 3648](https://www.rfc-editor.org/rfc/rfc3648.html)）、
Redirect References（[RFC 4437](https://www.rfc-editor.org/rfc/rfc4437.html)）、Bindings（[RFC 5842](https://www.rfc-editor.org/rfc/rfc5842.html)）、
POST Add Member（[RFC 5995](https://www.rfc-editor.org/rfc/rfc5995.html)）和 Prefer（[RFC 8144](https://www.rfc-editor.org/rfc/rfc8144.html)）。Forge 只为标准规定的 package 输出 DAV
token；SEARCH 使用 `DASL`，Quota、Sync、Current Principal、Add Member 和 Prefer 不发明 token。

根据 [RFC 4918 Section 18.3](https://www.rfc-editor.org/rfc/rfc4918.html#section-18.3)，
Class 3 表示新版基础语义，只要求 Class 1，**不蕴含 Class 2 锁**。因此使用
`DavClass3Profile` 得到 `DAV: 1, 3`；同时实现独立锁能力并选用
`DavClass2And3Profile` 才得到 `DAV: 1, 2, 3`。

产品自己根据请求的资源、principal、权限和运行时开关得出 `DavCapabilityDeclaration`，再交给唯一的入口 `plan_capabilities::<Provider>`。它先按 provider 的静态 profile 检查（compliance class、RFC package、部分更新及其范围写），再按各能力的协议规则校验，所以没有任何声明能绕过 profile：

```rust
let declaration = provider.declaration(&target).await?; // 产品自己的方法
let snapshot = aster_forge_webdav::discovery::capability::plan_capabilities::<DriveProvider>(
    declaration,
)?;

let options = aster_forge_webdav::wire::response::options_response(&snapshot);
let rejected = aster_forge_webdav::wire::response::method_not_allowed_response(&snapshot);
```

Rust 没有运行时 trait 反射，Forge 通过显式的 `DavCapabilityProvider` 聚合产品 impl：它只有 `type Profile`，support trait 由 provider 类型实现，profile 里列了产品没实现的 package 就编译不过。Forge 不扫描 handler，也不从字符串推测能力。PROPFIND 的子资源用同一个入口规划。

声明由配置和资源类型决定，是有限的。产品必须在启动时、以及每次重新加载配置时，用 `validate_capabilities::<Provider>(declarations)` 校验它能产生的每一个声明；有错误就拒绝启动或拒绝新配置（fail fast）。请求时仍遇到被拒绝的声明，`capability_plan_error_response` 回 500，并且同一轮失败只在第一次记一条 ERROR（带违反的规则），之后降为 DEBUG。

同一个 snapshot 是 `Allow`、`DAV`、`DASL`、`Accept-Patch`、OPTIONS、405、dispatch、body
policy、REPORT gate、live-property catalog 和 RFC 8144 preference 的唯一事实源。`Allow` 只广告
目标资源当前支持的方法；对尚未映射的 URL，snapshot 仍会把 GET、HEAD、DELETE、COPY、MOVE、
PROPFIND 和 PROPPATCH 纳入内部 dispatch，使对应 handler 能返回 404 或其他方法专属状态，而不会把这些方法
错误广告到 `Allow`。`gate_method` 把已知和未知方法接入这一 typed gate，产品不直接拼协议
discovery header。
SEARCH grammar 使用 `DavSearchGrammar` 分别声明 DASL coded-URL 与 XML namespace/local-name，
不会错误地从 URI 猜 QName。

provider trait 使用原生 `async fn` 和泛型静态分发，不为 capability lookup 引入
`Pin<Box<dyn Future>>`。package、method 和 resource set 使用定宽 bitset；descriptor 和 grammar
使用静态 slice，不建立运行时字符串 registry。RFC 8144 的 `Preference-Applied` 从固定规范值中
选择，不为每个请求拼接 `String`；request plan 只给出 eligibility，response composer 必须把实际
执行的 preference set 传给 `preference_applied_header`，失败响应不会误报已应用的行为。

## Live property catalog 与 quota

Forge 维护标准 live property 的静态 catalog，并从 capability snapshot 投影
`supported-method-set`、`supported-live-property-set`、`supported-report-set` 和
`supported-query-grammar-set`。package descriptor 负责 discovery 与 dispatch gate；每个高级
非 core REPORT 的具体请求 grammar 和执行 handler 仍由对应协议模块或产品 adapter 实现；core
`version-tree` 与 `expand-property` 已由 DeltaV 模块完整持有。声明其他 package 不等于伪装成其
全部操作已经落地。

## RFC 3253 core DeltaV

`plan_report_request_with_limits` 解析并通过 capability snapshot gate，返回
`DavReportRequest::{VersionTree, ExpandProperty, Other}`。`DavVersionTreeRequest` 保留 optional
`DAV:prop`、expanded namespace、客户端 lexical prefix 和 REPORT Depth；未携带 Depth 时按 RFC
默认 `Depth: 0`。`DavExpandPropertyRequest` 保留任意层 nested `DAV:property` 选择及每层
`name`/`namespace`。`version-tree` 的 `ANY` grammar 忽略未知 extension 子树；`expand-property`
只接受符合 RFC grammar 的 nested `DAV:property`。DTD/ENTITY、重复 `DAV:prop`、property-name character
data、缺失/非法 `name`、`expand-property` 的异名子元素和零 limits 都在 backend 调用前拒绝。

```rust
let request = aster_forge_webdav::methods::deltav::plan_report_request_with_limits(
    &snapshot,
    body,
    request_head.depth,
    report_limits,
)?;

match request {
    aster_forge_webdav::methods::deltav::DavReportRequest::VersionTree(request) => {
        let versions = product_history_adapter.versions(&target).await?;
        aster_forge_webdav::methods::deltav::version_tree_response(&request, versions)?
    }
    aster_forge_webdav::methods::deltav::DavReportRequest::ExpandProperty(request) => {
        aster_forge_webdav::methods::deltav::execute_expand_property(
            &product_property_adapter,
            target_href,
            &request,
            report_limits,
            &cancellation,
        ).await?
    }
    aster_forge_webdav::methods::deltav::DavReportRequest::Other { .. } => product_report_adapter.execute(request).await?,
}
```

`DavReportLimits` 分别限制 input bytes、XML depth、请求 selection AST 的嵌套层数与 property
节点数、执行期 resource expansion hops、visited resource 数、backend property lookup 数和最终
`DavMultiStatusLimits`；解析预算与执行预算不复用字段。`execute_expand_property` 在每次 backend
property lookup 和 href traversal 前检查 `DavCancellation`；产品 deadline 使用同一 cancellation
source。executor 维护 active href 集检测循环，区分 missing property、missing nested href、backend
failure、depth/resource/property/output limit 和 cancellation，不把持久化错误文本写进 DAV body。
带 nested `DAV:property` 时，值中的每个 `DAV:href`（包括结构化值内部的）都替换为 `DAV:response`，
其余元素、属性和文本原样保留；不含 href 的值原样返回（RFC 3253 §3.8）。
一份报告读到的全部 property（名字、值和其中的 href）合计不超过 `maximum_output_bytes`，超出返回 507。
已读的字节不退还：嵌套资源读到一半才返回 `NotFound` 时也计入，所以接近上限的报告可能在响应本来放得下时
得到 507；遇到时调高上限。

version-tree backend 返回 `DavVersionReportItem` 和 ordered `DavVersionProperty`。Forge 只输出请求
中的 properties；未提供的 requested property 进入 `404 propstat`，backend classification 进入对应
property-level status，unknown namespace/QName 原样保留。`version-name`、creator/comment、
predecessor/successor/checkout href sets 与可选 ETag/content length/type/last-modified 都使用同一
通用 property model，不再存在固定四字段 response shape。

旧的 `DavVersionXml` 与 `dav_version_multistatus_bytes` 已移除，不保留兼容 facade。调用方应直接构造
`DavVersionReportItem` / `DavVersionProperty`，并使用 `version_tree_response`；需要自定义输出预算时使用
`version_tree_response_with_limits`。

VERSION-CONTROL handler 使用 `plan_version_control_request` 得到
`DavVersionControlAction::{PutUnderVersionControl, AlreadyControlled}`，再把 plan 交给产品实现的
`DavVersionControlPort`。产品 port 在一个 writer transaction 中创建/复用 history 与 immutable
version、回滚失败、记录 audit，并返回 `DavVersionControlResult`；Forge 只组合空 `200` 或带未来
扩展子元素的 `DAV:version-control-response`。

PUT handler 已直接调用 `plan_versioning_method`。PROPPATCH、DELETE、COPY、MOVE 和 UNLOCK handler
也必须在产品副作用前调用同一 planner：checked-in PUT/PROPPATCH 根据 `DavAutoVersion` 选择 typed
auto-checkout plan；immutable version 的 PUT/PROPPATCH/MOVE 和按策略禁止的 DELETE 返回对应
`DavVersioningPrecondition` 与 DAV error condition；UNLOCK 可返回 `AutoCheckinOnUnlock`。产品执行
checkout/checkin、rollback、version persistence、quota、permission 和 audit，Forge 不接收产品
entity 或 repository。

PROPFIND 先通过 `live_property_requirements` 汇总本次真正需要的 metadata、lock、dead property、
quota、principal、sync token、add-member 和扩展值。`DavLivePropertyProvider` 每个资源只取得一次
batch snapshot，再由 `build_live_propfind_item_with_provider` 生成 propstat；不会按属性触发异步
N+1，也不会为 catalog 建立请求期集合。

`propname` 只返回属性名、不返回值（RFC 4918 §9.1），因此只取决定“名字是否存在”的值组：

| 值组 | `propname` 是否取 | 原因 |
| --- | --- | --- |
| `metadata` | 取 | content/validator 属性只在产品有值时才存在，例如无语言的资源没有 `getcontentlanguage` |
| `dead_properties` | 取 | dead property 的名字来自产品存储 |
| `quota` | catalog 含 quota 属性时取 | 无限额度省略 `quota-available-bytes`（RFC 4331 §2） |
| `extension_values` | catalog 含依赖产品 XML 的扩展属性时取 | ACL、DeltaV 等属性只在产品提供 XML 时存在 |
| `locks` | 不取 | 支持锁时 `lockdiscovery` 名字总存在，零锁也一样（RFC 4918 §15.8） |

产品通过 `DavLivePropertyValueSnapshot::active_locks` 返回 `DavActiveLocks::new(&locks, now, prefix)`：传入的是 `DavLock`，不是 XML；`now` 来自锁端口的 `DavLockSystem::now`。每个 `activelock` 只有一条渲染路径，和 LOCK 响应相同：`DAV:timeout` 是剩余秒数（§14.29），向上取整（仍有效的锁不会显示 `Second-0`），并且不超过 2^32-1（§10.7）。LOCK 在锁提交之前读取时钟，所以锁写入之后不会再出现任何失败。
| `current_principal`、`sync_token`、`add_member` | 不取 | 名字由 capability snapshot 决定 |

RFC 4331 quota 语义固定为：

- `quota-used-bytes` 与 `quota-available-bytes` 默认不进入 `allprop`，显式 `include` 或 `prop` 才取值；
  ACL、DeltaV、Ordered Collections、Redirect References、Bindings、Sync 和 Add Member 中标准原文
  明确要求省略的扩展属性也遵循同一规则。
- `propname` 只列出当前有定义的 quota 属性；无限额度用 `available_bytes: None` 表示，此时省略
  `quota-available-bytes`，显式请求得到 404 propstat。
- collection/mount root 启用 quota 后必须提供 `quota-used-bytes` 快照；缺失返回 typed
  representation error，而不是猜零。file 上未定义的 quota 值按 404 property 处理。

产品仍拥有 quota 计算、权限、事务和持久化；Forge 只拥有 RFC 属性选择、发现、值形状和错误分类。

## PUT、partial PUT 与 PATCH

普通 PUT 只由 `DavMethod::Put` 控制，语义始终是完整替换。partial PUT、RFC 5789 PATCH 和私有 `X-Update-Range` 不共享开关，默认全部关闭：

- 未声明 partial PUT 时，任何 PUT `Content-Range` 都在正文和存储写入前规划为 `400 Bad Request`。
- 未声明私有兼容能力时，PUT `X-Update-Range` 同样规划为 `400`，不会被当作普通 PUT 忽略。
- PATCH 只运行 sabre/dav 部分更新这一种格式（见下文）；未声明它时 PATCH 不得出现在 method set，OPTIONS 也不会输出 `Accept-Patch`。
- beta.1 没有产品自定义的 RFC 5789 patch 格式：还没有应用 patch document 的端口，Forge 不留任何让产品自己执行的 PATCH 路径。端口 `DavPatchSystem` 和它的声明在 AsterForge #631（0.1.0-beta.2）一起加入。

```rust
use aster_forge_webdav::wire::request::{DavMethod, DavMethodSet};
use aster_forge_webdav::discovery::capability::{
    DavPartialPutCapability, DavPrivateUpdateRangeCapability, DavWriteCapabilities,
    DavWritePrecondition,
};

declaration.methods = DavMethodSet::from_methods(&[
    DavMethod::Options,
    DavMethod::Put,
    DavMethod::Patch,
]);
declaration.writes = DavWriteCapabilities {
    partial_put: DavPartialPutCapability::ContentRangeBytes {
        precondition: DavWritePrecondition::RequireStrongIfMatch,
    },
    private_update_range: DavPrivateUpdateRangeCapability::XUpdateRange {
        precondition: DavWritePrecondition::Optional,
    },
    ..DavWriteCapabilities::default()
};
```

provider 的 associated profile 必须同步声明静态上限。partial PUT 使用 `DavWithPartialPut<Base>`，sabre/dav 的 `X-Update-Range` PATCH 使用 `DavWithPrivateUpdateRange<Base>`；wrapper 可以组合。两个 wrapper 分别要求 provider 实现 `DavPartialPutSupport` 或 `DavPrivateUpdateRangeSupport`，缺少 impl 会在编译期报错；两个 support trait 都用 `type Writes: DavWriteSystem` 指明执行部分更新的写端口。fail fast：写端口的 `RangeHandle` 是 `DavNoRangeWrite`（没有实现范围写）时，声明部分更新的 snapshot 拒绝构建，返回 `DavCapabilityPlanError::PartialUpdateWithoutRangeWrite`，错误信息指明要实现 `open_range_write`；这在类型上静态判定（`DavRandomWriteHandle::IMPLEMENTED`），不会变成每个请求的 405 或 500。运行时 declaration 仍按资源类型、权限和配置投影，但不能超过静态 profile。

`methods::put::put` 用同一个 capability snapshot 规划 PUT：完整替换或 `Content-Range` 部分 PUT。Forge 使用 `headers::ContentRange` 解析 RFC 9110 `bytes` range，拒绝 unsatisfied、重复、溢出、非法 complete length 和已声明 `Content-Length` 不一致；body 的实际字节数由 Forge 在写入时核验，与范围不符时放弃写入（400）。

其他方法的 body 由 adapter 按 snapshot 规划的 `DavBodyPolicy` 收集，bounded policy 在读流时执行上限，stream policy 保留 payload 流。

Axum adapter 的对应入口接收整个 `Request` 并按同一 policy 消费 body；policy 为 `Empty` 时第一个非空 chunk 即返回 `DavBodyError::BodyNotAllowed`，有界 policy 在读流过程中执行上限：恰好 `maximum` 字节通过，跨过上限的那个 chunk 立即返回 `DavBodyError::BodyTooLarge`，不会先缓冲整个 body。读取错误只按类型分类，不看错误文本：上游的 `http_body_util::Limited`（axum `DefaultBodyLimit` 下的 `with_limited_body`、tower-http `RequestBodyLimitLayer`）先截断 body 时，adapter 在错误的 source chain 中找到 `LengthLimitError`，返回 `BodyTooLarge`（`Empty` policy 下为 `BodyNotAllowed`）；其余读取错误一律是 `ReadFailed`。两个 adapter 返回同一个 `DavBodyError`，用 `body_error_response` 映射为 400/413/415：

```rust
let prepared = aster_forge_webdav::transport::axum::prepare_request_body(
    body_policy,
    request,
)
.await?;
```

以上能力只定义协议和 transport contract。产品 adapter 负责 partial write 的 staging、provider session、quota、checksum、dedup/refcount、失败清理、audit 和最终 commit。依据 [RFC 9110 Section 14.5](https://www.rfc-editor.org/rfc/rfc9110.html#section-14.5)，partial PUT 只在产品确认的 client private agreement 下启用；PATCH 行为与 `Accept-Patch` 以 [RFC 5789](https://www.rfc-editor.org/rfc/rfc5789.html) 为准。

## 下载与写入 ports

读取、顺序写和随机写是三组独立能力：

- `DavRepresentation` 是一个已选定的版本：实现 `DavMetaData`，并用 `open(range)` 打开这个版本的全部内容或一段 range。`open` 不接收路径，所以响应的 ETag、`Content-Range` 和实际字节总是来自同一版本（RFC 9110 §8.8.1、§15.3.7），multipart 的每一段也是如此。每次打开返回 `DavOpenedDownload`，同时携带 stream 与精确 `expected_length`。
- `DavWriteSystem` 打开 `DavWriteHandle`。普通 writer 只接收顺序 `Bytes` chunk，并通过 `finish` 提交或通过 `abort` 清理；它不包含 read、seek 或虚假的随机写能力。顺序写总是替换整个表示。
- PUT 由 `methods::put::put` 执行，它从计划得到 `DavWriteMode`，传给 `DavWriteSystem::open_write(target, mode, options)`：`CreateOrReplace`（普通 PUT）、`CreateOnly`（`If-None-Match: *`，已存在时失败）、`ReplaceOnly`（单独的 `If-Match: *`；目标不存在时失败）、`ReplaceUnchanged(&version)`（需要绑定版本的前置条件——具体 entity tag 的 `If-Match`、entity tag 的 `If-None-Match`、生效的 `If-Unmodified-Since`、未标签 `If` 的 entity-tag 条件：Forge 对读到的 metadata 求值后，经 `DavWriteSystem::version(&metadata)` 取 backend 自己的版本标识，提交时仍是当前版本才写）。mode 不允许这次写入时，backend 返回 `DavWriteError::PreconditionFailed`，`write_error_response` 回答 412。条件头求值之后目标仍可能出现或消失（例如中间有一个 DELETE 提交），所以 backend 在提交写入的事务里（`finish`）再判断一次（RFC 9110 §9.3.4、§13.1.1、§13.1.2）；`CreateOrReplace` 因此要求 backend 在事务内按名字解析目标，在那里决定新建（查父集合的锁）还是替换（查资源的锁）。部分更新经 `DavWriteSystem::open_range_write` 只修改已有的表示，从不新建；目标不存在时回 409。
- range write 是 `DavWriteSystem` 的一部分（`type RangeHandle`、`open_range_write`），不支持部分更新的 backend 写 `type RangeHandle = DavNoRangeWrite;`。`DavRandomWriteHandle::write_at` 显式接收 offset，不把远端对象存储伪装成本地 seekable file；越过末尾时空隙读作零字节。

这三组新 port 使用 associated metadata/handle 和 `impl Future` 静态分发。Forge 不要求为 open、每个写入 chunk、finish 或 abort 分配 boxed future/handle；产品只有在自身需要运行时异构 backend 时才在自己的 adapter 边界做 type erasure。下载 body 最终保留一次现有 stream type erasure，用于把异构 storage stream 放入 transport-neutral response。

GET/HEAD handler 先把请求路径解析一次，把得到的 representation 交给 `plan_download_response`。返回的 plan 持有这个 representation，只能通过 `plan.download.open()` 打开，所以响应头（包括 `Content-Type`）和字节不可能来自两次解析。Forge 会选择 full/range open，并核对 backend 声明的长度与协议 plan；HEAD、304、412 和 416 的 empty body 不会打开 storage stream。`If` header 用 `enforce_if_header_with_representation(&filesystem, &locks, &resource, &representation, prefix)` 求值：请求目标的条件按这份 representation 的 entity tag 比较，而不是再读一次 metadata（RFC 9110 §8.8.1、RFC 4918 §10.4.3）；标签指向的其他资源仍读 `filesystem.metadata`。

下载响应带 `Content-Encoding: identity`。RFC 9110 §8.4 说这个名字留给 `Accept-Encoding`，不应写在这里；保留它是因为 actix-web 的 `Compress` 和 tower-http 的 `CompressionLayer` 在默认设置下只认已有的 `Content-Encoding`，都不看 `Cache-Control: no-transform`。被压缩的响应会带着原字节的强 ETag，之后的 `Range` 请求也会指向客户端没收到过的字节。

```rust
let aster_forge_webdav::wire::response::DavDownloadPlan { response, download } =
    aster_forge_webdav::wire::response::plan_download_response(&headers, DavDownloadMethod::Get, representation)?;
let opened = download.open().await?;
```

选定的版本可能在打开之前被清理。`DavRepresentation::open` 此时返回 `NotFound`，plan 返回
`DavDownloadOpenError::RepresentationGone`。资源通常还有新版本，所以不能回 404；请求没有带条件时也不能回
412（RFC 4918 §12.1）。handler 应重新解析并重新规划一次，让 `If-Match`、`If-Range` 和 `Range` 按当前版本求值；
第二次仍然失败说明存储有问题，返回 500。其他存储错误不要映射成 `NotFound`。

普通 `plan_download_response` 保持 single-range 高效路径；需要 multipart 时，产品必须显式传入
`DavMultiRangePolicy`：

```rust
let limits = aster_forge_webdav::wire::response::DavMultiRangeLimits::new(
    8 * 1024, // Range header bytes
    16,      // raw range specs
    8,       // final segments
    64 * 1024 * 1024, // selected representation bytes
    8,       // backend range opens
);
let plan = aster_forge_webdav::wire::response::plan_download_response_with_multi_range(
    &headers,
    DavDownloadMethod::Get,
    representation,
    aster_forge_webdav::wire::response::DavMultiRangePolicy::new(
        limits,
        80, // coalesce gaps no larger than the multipart overhead budget
        aster_forge_webdav::wire::response::DavRangeLimitBehavior::IgnoreRange,
    ),
)?;
```

多段规划遵循 [RFC 9110 Section 14.2](https://www.rfc-editor.org/rfc/rfc9110.html#section-14.2)、
[Section 14.6](https://www.rfc-editor.org/rfc/rfc9110.html#section-14.6) 和
[Section 15.3.7.2](https://www.rfc-editor.org/rfc/rfc9110.html#section-15.3.7.2)：单个 raw
range 永远走普通 `206`，多个 raw range 才允许生成 `multipart/byteranges`；顶层响应不带
`Content-Range`，每个 part 都带自己的 `Content-Type` 与 `Content-Range`。不可满足的成员会被
丢弃，全部不可满足时返回 `416`；重叠、相邻和不超过显式阈值的间隔按请求顺序合并。

所有 hard limits 在 backend 打开前生效。multipart plan 的 `open` 会先为每个最终 segment
调用一次 `DavRepresentation::open`，核对每个 stream 的精确长度，再返回一个增量 framing
stream；它不会把 representation 拼成完整 `Vec<u8>`。short read、过读或中途 backend error
会直接结束响应流，不补零，也不会伪造 closing boundary。空 chunk 不会在同一次 poll 内反复
轮询 backend：stream 唤醒自身并返回 `Pending`，避免持续空 chunk 时空转。客户端取消时，尚未消费的 backend
streams 会随 transport stream 一起释放。

完整 PUT 使用 `DavWriteSystem::open_write`；部分更新只在声明能力后使用 `DavWriteSystem::open_range_write`。LOCK 在未映射 URL 上创建空资源（§7.3），由 `DavLockSystem::lock` 在同一个事务里创建资源并加锁。

这一版直接移除了混合 `DavFile` 与 `OpenOptions`。下游迁移时把原 `open` 拆为 download、sequential write 和可选 random write impl；不保留只返回 unsupported/forbidden 的旧 read/seek facade。

## 每个请求只解析一次 target

读端口不接受 `DavPath`，而是接受产品自己的已解析值：`DavResolve::Target`。`DavResolve` 是唯一的解析端口，
`DavFileSystem` 和 `DavIfStateResolver` 都以它为父 trait。产品在请求开始时调用一次
`DavRequestResource::resolve(&filesystem, &request_head)`，之后 `metadata`、`DavLockSystem` 的 `discover`、
`discover_members`、`conflicting_locks`，以及 `lock` / `unlock` / `refresh` 收到的 `DavLockAcquireRequest` /
`DavLockRemoval` / `DavLockRenewal`，都拿这个值。按 id 存资源的产品因此每个请求只把路径转成资源一次；
第二次解析同一个 target 没有输入可用，由编译器保证。

- target 实现 `DavTarget`，Forge 只通过 `DavTarget::path` 读它的路径，所以路径和解析结果不会不一致。
- 类型归产品所有，只由产品的 `resolve` 构造。Forge 不要求 `Clone` 或 `'static`，也不跨调用保存它。
- `DavLockSystem::Target` 必须与 `DavFileSystem::Target` 相同：引擎函数对两个端口泛型，写成
  `F: DavFileSystem` 和 `L: DavLockSystem<Target = F::Target>`，两个 backend 不一致时无法编译。
- 所有端口方法都返回 `impl Future<Output = ...> + Send`，实现可以直接写 `async fn`；错误统一是
  `DavBackendError`（按 `DavBackendErrorKind` 分类），没有第二套文件系统错误。
- 请求自己的资源是 `DavRequestResource<'h, T>`，只能由 `DavRequestResource::resolve` 从解析好的 `DavRequestHead` 构造，
  并持有这个 head。`DavRequestHead` 和 `DavRequestTarget` 的路径字段是私有的（读用 `target()`），只来自对请求的解析，
  所以不能为别的路径造一个 head。`enforce_if_header`、`enforce_if_header_with_backends`、`enforce_if_header_with_representation`、`plan_conditionals*` 和
  `resolve_mutation_credentials` 只收这个资源，`If` header、origin 和 method 都从它的 head 读，资源和 header 不会来自两个请求；
  目的地、父级或 `If` 标签资源都是普通的 `T`，传不进去。
- mount 内每个路径都能解析。不存在的路径，**包括祖先集合不存在的路径**，解析为未映射的 target，它的 `metadata` 是
  `DavBackendErrorKind::NotFound`。按 id 查找的 adapter 在第一个缺失的段停下，返回未映射的 target，而不是错误；协议答复由引擎给出
  （需要状态的 `If` 条件 412，父集合缺失 409），父集合的锁仍然作用于它。`resolve` 的错误是 `DavResolveError`
  （`Forbidden`、`InvalidInput`、`Internal`），没有 “not found”，返回它的 adapter 编译不过。
- target 描述的是解析那一刻的资源。提交的写入（`create_dir`、`open_write`、`open_range_write`）收同一个 target，在自己的事务里按路径重新解析并复核。`DavWriteMode` 是前置条件求值时的状态：`ReplaceUnchanged(&version)` 的 `version` 是 `DavWriteSystem::version(&metadata)` 给出的 backend 自己的版本标识（`type Version` 由 backend 选，例如实体版本或行版本快照），`DavMetaData` 不必携带或暴露产品行；backend 只在它仍是当前表示时提交，否则 `PreconditionFailed`（412，RFC 9110 §13.1.1），所以求值和提交之间插进来的写入不会被覆盖。`version()` 返回 `None`（metadata 不能给出可比较的版本）时，需要 `ReplaceUnchanged` 的写入回 412，不会无绑定地写；`ReplaceOnly` 和 `CreateOnly` 不要求版本令牌。没有修改时间的资源上 `If-Unmodified-Since` 被忽略（RFC 9110 §13.1.4），不产生这种绑定。
- 请求的路径在 head 之前就有（`DavRequestTarget::target()`）。产品在这里解析一次，能力快照用它，解析出 head 后用 `DavRequestResource::bind(&head, target)` 绑定；路径不一致返回 `DavTargetMismatch`。
- LOCK 总是锁请求自己的资源：只有 `methods::lock::lock` 构造 `DavLockAcquireRequest`，`DavLockSystem::lock` 通过
  `request.target()` 拿到请求的同一个解析结果。backend 在事务前从它判断资源是否存在、lock-null 资源建在哪里，不再解析路径；
  事务里仍要复核，因为资源可能已经出现或消失。产品测试自己的锁端口时，用 `test-support` feature 的
  `testing::{lock_acquire_request, lock_renewal, lock_removal, mutation_credentials}` 构造这些值，不需要请求 head；
  `testing::assert_refresh_refuses_expired_lock` 检查后端在刷新事务里拒绝过期锁（返回 `TokenMismatch`）。
- `If` header：无标签的列表和标签等于请求资源的列表读请求的 target，不再解析；集合带不带结尾 `/` 算同一个资源。
  其他标签资源每个资源解析一次、读一次状态，不论有几个列表提到它。
- 修改还要检查父集合：`resolve_parent` 解析一次父级，得到 `DavParent<T>`，再传给 `enforce_parent_collection` 和
  `enforce_parent_unlocked`。这两个函数只收 `DavParent`，不能传入别的资源。
- 列目录时，page request 用枚举器的 `DavResolve::Target`（`DavDirectoryEnumerator: DavResolve`）指明集合，分页不再解析路径。
  递归 COPY/MOVE/DELETE 执行器只知道根以下集合的路径，对每个要列的集合调用一次 `resolve`；解析只有这一个端口，同一个枚举器两边都能用。

```rust
// 每个请求一次。
let resource = aster_forge_webdav::ports::backend::DavRequestResource::resolve(&filesystem, &request_head).await?;
// MOVE：目的地和两个父级各解析一次。
let destination = filesystem.resolve(&destination_path).await?;
let source_parent =
    aster_forge_webdav::methods::resource::resolve_parent(&filesystem, resource.target()).await?;
let destination_parent =
    aster_forge_webdav::methods::resource::resolve_parent(&filesystem, &destination).await?;
aster_forge_webdav::methods::resource::enforce_parent_collection(&filesystem, &destination_parent).await?;
```

## 锁凭据与锁创建者

修改资源或锁的每个方法都先调用一次 `resolve_mutation_credentials`，再把得到的 `DavMutationCredentials` 用于所有锁检查。
一个请求只有同时满足三个条件，才能修改被锁保护的资源：

1. 整个 `If` header 求值为真，否则 412（RFC 4918 §10.4.3）。
2. 请求提交了这把锁的 token。token 出现在 `If` 里就算提交，与 resource tag 和 `Not` 无关（§7.5.2、§10.4.1）。
3. 已认证的 principal 就是锁的创建者（§6.4）。

产品只提供事实：请求的 `DavPrincipal`，以及每把锁的 `DavLock::creator`。判断由 Forge 完成，没有跳过检查的开关。
预检（`enforce_unlocked`）和 backend 在写事务内的复核使用同一个判断：`credentials.blocking_lock(target, depth, locks, now)`。`depth` 和锁的深度都是 `DavTreeDepth::{Zero, Infinity}`，锁的范围是 `DavLockScope::{Exclusive, Shared}`。
它针对整组锁作答，因为共享锁的规则无法逐把判断。`DavLockFacts::root` 是从层级顶端到锁根的节点，可以是 URL 路径的各段，
也可以是产品自己的资源 id，只要与 `target` 用同一套层级，并且同级节点互不相同。

```rust
let credentials = aster_forge_webdav::ports::credential::resolve_mutation_credentials(
    principal, // DavPrincipal::Authenticated(id) or DavPrincipal::Anonymous
    &filesystem,
    &locks,
    &resource, // DavRequestResource: the request's own resource, resolved once
    prefix,
)
.await?;
aster_forge_webdav::methods::lock::enforce_unlocked(&locks, resource.target(), DavTreeDepth::Zero, &credentials).await?;
aster_forge_webdav::methods::lock::enforce_parent_unlocked(&locks, &source_parent, &credentials).await?;
```

- `DavPrincipalId` 是不透明的稳定标识，只用于比较，不会发给客户端。
- 匿名请求不能创建或刷新锁，也不满足任何锁。`methods::lock::lock` 在读 body 之前回 403（RFC 4918 §6.4 不要求服务器接受匿名 LOCK）。
  能认证客户端的服务器应在调用前自己回 401，并带上自己的 `WWW-Authenticate`。
- `creator` 为 `None` 表示这把锁不是由 WebDAV principal 创建的，或者没有记录创建者。它照常出现在 `lockdiscovery`
  中，但任何 WebDAV 请求都不能使用、刷新或解除它，只能等它超时或由产品解除。
- 别人的共享锁 L 不会阻止请求，条件是自己有一把已满足的共享锁，覆盖了 L 在本次操作范围内保护的全部资源（§6.2、§7.4）。
  例如两人分别锁住 `/a/` 和 `/a/x` 时都能 PUT `/a/x`；但 `/a/` 上的 depth 0 锁不能让人删除别人用 infinity 锁保护的 `/a/`。
  两种情况会保守地回 423：几把自己的锁合起来才覆盖 L；深度操作中，别人是 infinity 锁、自己是 depth 0 锁，而锁根恰好没有成员（文件或空集合）。
- `blocking_lock` 每个目标调用一次，不能合并锁集合：DELETE 是资源加父集合，COPY 是 destination 加它的父集合，MOVE 是两端都查。
  创建新资源时只查父集合。完整的表在 `blocking_lock` 和 `DavMutationStepKind` 的文档里。
- `creator` 为 `None` 的锁无论是否共享，都会阻止请求，也与任何新的 WebDAV 锁冲突。
- 列表中过期的锁由 Forge 按 `DavLockSystem::now` 排除。`lock` 和 `refresh` 在自己的事务里、拿到行锁之后检查过期：新锁忽略过期锁，过期的锁不能被刷新复活。产品测试用 `testing::assert_refresh_refuses_expired_lock` 验证自己的 `DavLockSystem::refresh` 对过期锁返回 `DavLockError::TokenMismatch`。
- 加锁冲突（`DavLockError::Conflict { lock_root }`）回 423 和指向锁根的 `no-conflicting-lock`（§9.10.6）。
- 修改单个资源时，预检和写事务用同一个错误类型 `DavWriteError`，并都由 `write_error_response` 生成响应。`create_dir`、
  `open_write`、`open_range_write`、`finish` 和 `version_control` 在事务里才发现的锁，因此与预检得到同样的 423。
  token 已提交但锁不能用时，423 不带 `lock-token-submitted`，以免让客户端重复提交。
- 锁拒绝请求的原因只有一种表示：`DavLockRefusal`。`TokenNotSubmitted` 是没有提交 token，`NotUsable` 是提交了 token
  但这个 principal 不能用这把锁。它由 `blocking_lock` 返回值的 `refusal(&lock_root)` 生成，`DavWriteError::Locked`、
  `DavMutationStepError::Locked` 和 `DavLockError::ParentLocked` 都原样持有它，不逐字段复制。
- LOCK 会新建资源、而父集合的锁不满足时，Forge 在调用端口前回 423 和 `lock-token-submitted`；端口在事务里复核，
  返回 `DavLockError::ParentLocked(refusal)`，回应相同，因为客户端缺的是 token，不是锁冲突（§7.3、§7.4）。
- MKCOL 有两个自己的状态码：`AlreadyExists` 回 405，`NotFound`（缺少父集合）回 409（§9.3.1）。
- UNLOCK 只允许创建者，或者 `DavLockSystem::may_remove_lock` 认可的特权用户，否则 403（§9.11.1）。该特权默认没有人拥有，
  只对 UNLOCK 有效，也不适用于 `creator` 为 `None` 的锁。
- 刷新只允许创建者。

## PUT 与 MKCOL 由 Forge 执行

产品只实现 `DavWriteSystem` 和 `DavFileSystem::create_dir`。按 [RFC 9110 §13.2.1](https://www.rfc-editor.org/rfc/rfc9110#section-13.2.1) 的顺序，先给出不依赖前置条件的错误，再求值前置条件：

| 方法 | 顺序与状态码 |
| --- | --- |
| `methods::put::put` | 未声明 405（不读 backend）→ 无父集合 409（[RFC 4918 §9.7.1](https://www.rfc-editor.org/rfc/rfc4918#section-9.7.1)）→ 集合 405（§9.7.2，Forge 的选择）→ 资源或父集合的锁 423 → `If` 和 HTTP 前置条件 412 → `open_write`（带求值时的 `DavWriteMode`）、逐块写入 body、`finish` → 201 + `Content-Location` / 204。body 读取失败时 abort，回 400。带 `Content-Range` 的部分 PUT 见下。 |
| `methods::resource::mkcol` | mount root 或已映射 URL 405（[§9.3.1](https://www.rfc-editor.org/rfc/rfc4918#section-9.3.1)）→ 无父集合 409 → 父集合的锁 423 → `If` 和对未映射目标求值的 HTTP 前置条件 412（`If-Match` 在这里总为假）→ `create_dir` → 201 + `Content-Location`；事务里发现已存在 405、父集合消失 409、空间不足 507。所有响应 `no-store`。MKCOL body 由 transport 按空 body policy 回 415（§9.3）。 |

锁的拒绝（423）在前置条件（412）之前：RFC 9110 §13.2.1 规定在方法执行前就能发现的失败优先；锁 token 无论 `If` 是否成立都算提交（RFC 4918 §10.4.1），LOCK 新建资源时的父集合检查同理。

## 部分更新

两种机制都由 Forge 执行，经 `DavWriteSystem::open_range_write` 写入已有表示的某个范围，产品只实现这个端口（不支持部分更新的 backend 写 `type RangeHandle = DavNoRangeWrite;`）：

| 机制 | 规范 | 行为 |
| --- | --- | --- |
| `Content-Range` 的 PUT（`DavPartialPutCapability::ContentRangeBytes`） | [RFC 9110 §14.5](https://www.rfc-editor.org/rfc/rfc9110#section-14.5)，语法 §14.4 | 用内容替换指定范围，回 204；未声明时 400（§14.5 SHOULD）；目标不存在 409（选择：§14.5 没有规定，PUT 的部分更新需要已有表示）；body 与范围长度不符 400 |
| sabre/dav 部分更新（`DavPrivateUpdateRangeCapability::XUpdateRange`）：PATCH + `Content-Type: application/x-sabredav-partialupdate` + `X-Update-Range` | **不是 RFC**，唯一规范是 sabre/dav 文档 <https://sabre.io/dav/http-patch/> | `bytes=S-E`、`bytes=S-`、`bytes=-N`、`append`；400、411、415（带 `Accept-Patch`，列出 snapshot 声明的全部格式；`Content-Type` 带参数也是 415，同 sabre/dav 的整串比较）、416；目标不存在 404（[RFC 5789 §2.2](https://www.rfc-editor.org/rfc/rfc5789#section-2.2) "Resource not found"）；越过末尾的空隙填零字节；204。声明后快照在 `Accept-Patch` 列出媒体类型，在 `DAV` 加 `sabredav-partialupdate`，并要求方法里有 PATCH |

两者都按 RFC 9110 §13.2.1 的顺序检查，条件更新用 `DavWriteMode::ReplaceUnchanged` 绑定到求值时的表示，在提交时复核。PUT 带 `X-Update-Range` 回 400：它是 PATCH 的头，忽略它会把整个表示换成一个片段。

transport 用 `transport::actix::body_stream(&mut payload)` 或 `transport::axum::body_stream(body)` 把请求内容交给 `put`。

COPY/MOVE 的某一步被锁拒绝时，端口只返回 `DavMutationStepError::Locked(refusal)`；`refusal.checked()` 是被拒绝的那次检查的资源，Forge 据此判断是哪一侧（§9.8.5、§9.9.4）：COPY 总是目标侧；MOVE 中检查的是源或源的父集合（§7.4）时是源侧，其余是目标侧。共享锁可能在源侧被自己的锁放行、在目标侧拒绝，这时报在目标 URL 下。产品 store 的锁错误常常不带路径：`checked` 是 `Option<DavPath>`，不知道时填 `None`，不要伪造路径；对 MOVE 该拒绝报在目标侧（COPY 总是目标侧，DELETE 只有一侧）。`IfHeader::submitted_lock_tokens()` 返回 `If` 里出现的、去重排序的非 `DAV:` 锁 token（§10.4.1、§7.5.2），产品在事务内复核 token 时直接用它，不必自己扫 `If` 语法树。

## LOCK 与 UNLOCK 由 Forge 执行

产品只实现 `DavLockSystem`，整个方法由 Forge 跑完（[RFC 4918 §9.10](https://www.rfc-editor.org/rfc/rfc4918#section-9.10)、
[§9.11](https://www.rfc-editor.org/rfc/rfc4918#section-9.11)）：

```rust
let resource = DavRequestResource::resolve(&filesystem, &request_head).await?;
let response = match request_head.method {
    DavMethod::Lock => {
        aster_forge_webdav::methods::lock::lock(
            &filesystem, &locks, &resource, principal, body, maximum_timeout, prefix,
        )
        .await
    }
    DavMethod::Unlock => {
        aster_forge_webdav::methods::lock::unlock(&filesystem, &locks, &resource, principal, prefix).await
    }
    _ => unreachable!(),
};
```

| 步骤 | 规则 | 结果 |
| --- | --- | --- |
| 匿名 principal | §6.4 | 403，不读 body |
| `Timeout` | §10.7：取第一个能识别的值，不超过 `maximum_timeout`；`Infinite` 和缺省取上限 | 无法识别的值 400 |
| 刷新：无 body，`If` 恰好一个锁 token | §9.10.2；忽略 `Depth` | 否则 400 |
| 新锁：`DAV:lockinfo`，`Depth` 0 或 infinity，缺省 infinity | §9.10.3、§14.11 | 否则 400；外部实体 403 |
| `If` header | §10.4 | 为假 412 |
| 未映射 URL 上的新锁会新建资源 | §7.3、§7.4：父集合的锁 | 不满足 423 `lock-token-submitted` |
| 端口 `lock` / `refresh` / `unlock` | §9.10.3、§9.10.6、§9.11.1 | 200/201 + `Lock-Token`；刷新 200 无 `Lock-Token`；资源本身或祖先上的冲突锁 423 `no-conflicting-lock`；depth infinity 的锁被成员上的锁挡住时 207（成员 423、Request-URI 424，§9.10.3 优先于 §7.4 的 423）；刷新 412 / UNLOCK 409 `lock-token-matches-request-uri`（无标签 `If` 已为假时也带这个条件）；父集合缺失 409；锁数量上限 507（§11.5，Forge 的选择）；UNLOCK 204 |

RFC 4918 §10.7 允许服务器不采纳 `Timeout`（§6.6 由服务器选择期限），所以 WebDAV 协商出的锁总是有限的：`DavLock.timeout_at` 写入 `Some(现在 + timeout)`。`timeout_at: None` 只表示产品自己存下的不过期锁（例如非 WebDAV principal 创建的锁），`lockdiscovery` 按 §14.29 把它渲染为 `Infinite`。

所有 LOCK 和 UNLOCK 响应都带 `Cache-Control: no-store`（§9.10、§9.11：响应不得缓存）。

## 协议所有权

Forge 负责：

- `DavPath` 的百分号解码、dot-segment 规范化和 mount escape 拒绝；`DavPath::new` /
  `decode_relative_path` 只处理 encoded request input，canonical parent 与 decoded backend
  child 变换分别使用 `DavPath::parent` 和 `DavPath::join_child`，不会把 literal `%` 名称再次解码。
- WebDAV 方法、`Depth`、`Overwrite`、`Destination`、`If`、`Timeout` 和 `Lock-Token` header 解析。
- `If` tagged-resource 归一化、AND/OR/Not 状态机，以及只暴露 ETag/lock token 的 resolver port。
- 通过 `DavFileSystem` / `DavWriteSystem` / `DavLockSystem` 统一执行 `If`、资源锁、父级锁、父集合存在性与 LOCK lock-null 文件前置条件；产品不再复制 resolver/guard。
- LOCK/UNLOCK 整个方法：acquire/refresh 选择、timeout/token/body 校验、`If`、父集合锁、端口调用和全部响应。
- COPY/MOVE/DELETE 的资源路径关系、typed partial failure、207 与 201/204 响应选择。
- 每个标准 DAV 方法的 empty/bounded XML/stream/unused body policy、PATCH format 专属 bounded/stream policy，以及 Actix bounded-body adapter。
- request head 保留规范化后的请求 origin；Actix adapter 按已规划的 body policy 完成 empty/XML/bounded/stream body preparation。
- parsed request target 借用并保留同一个 mount boundary，method parser 使用它校验 `Destination`，调用方不能为目标和目的地传入两套 prefix。
- 通过 `plan_http_conditionals` 统一执行 method-aware HTTP conditional request planning：
  `If-Match`、`If-Unmodified-Since`、`If-None-Match`、GET/HEAD
  `If-Modified-Since`，以及 GET `Range` / `If-Range` 的后续资格。
- HTTP entity-tag 语法、RFC `#rule` 多 field-line 合并、强/弱比较、mapped/unmapped
  资源语义，以及 `304` / `412` 结果选择。
- `DavConditionalPlan::apply_response_headers` 统一规划 `200`、`206`、`304`、`412`、
  `416` 的 `ETag` / `Last-Modified` validator contract。
- GET/HEAD 的 200/206/304/416 response planning、单段 byte range 选择与读取区间。
- PUT 的 `If-Match` / `If-None-Match` 前置条件、`DavWriteMode` 选择、`X-Expected-Entity-Length` 优先级、collection target 405 拒绝和 201/204 成功响应选择。
- `DavRequestHead`、`DavResponse`、`DavEvent` 等协议模型。
- `DavEvent::completed` 从 request head 生成脱敏完成事件；`DavOperationObservations` 只携带可选 bytes、range/resource/backend count、failure class 和 stream outcome，不携带 `If` token、凭据、object key 或正文。
- PROPFIND、PROPPATCH、LOCK、REPORT、VERSION-CONTROL 的 XML 安全校验、QName 语法和未知扩展处理。
- PROPFIND 的 allprop/include/propname/prop selector、去重和 200/404 propstat 分组。
- PROPFIND 的 `Depth: infinity` 策略：`parse_propfind_depth(headers, policy)` 与 `parse_known_method(..., propfind_depth)` 要求调用方显式传 `DavPropfindDepthPolicy::{FiniteOnly, AllowInfinity}`；`FiniteOnly`（推荐的默认选择）把 `Depth: infinity` 和缺省 `Depth`（RFC 4918 §9.1 视为 infinity）拒绝为 `DavProtocolErrorKind::PropfindFiniteDepth`（403，`protocol_error_response` 生成 RFC 4918 §9.1.1 的 `DAV:propfind-finite-depth` XML error body）；`AllowInfinity` 照常解析。产品按部署选择策略。
- 解析边界：`parse_if_header` 最多接受 1,024 个 tagged resource group，超出返回 400；`parse_delete_depth` 与 `parse_copy_depth` 一样拒绝 `Depth: 1`（400），DELETE 只接受 `0`、`infinity` 或缺省。重复方法头：非列表头 `Depth`、`Overwrite`、`Destination`、`If`、`Lock-Token` 同名多行一律 400（RFC 9110 §5.3 规定非列表字段不得多行，固定错误文案，不静默取首）；`Timeout` 是列表头（RFC 4918 §10.7 `1#TimeType`），所有同名行按接收顺序合并后解析候选，任意一行非 UTF-8 也是 400。`DavLockRefusal` 的 `Display` 是固定文本，不含客户端可影响的 lock root（root 经 `lock_root()` 与 423 的 `DAV:lock-token-submitted` href 给出）；锁 token 提交的比较使用 `aster_forge_crypto::constant_time_eq`。
- PROPPATCH 的状态分组、PROPFIND/PROPPATCH XML error mapping、finite-depth 与 207 response composition。`plan_atomic_proppatch` 按每个属性的 `DavPropertyProtection`（标准 live 属性用 `live_property_protection` 判断）给出 typed `DavProppatchOutcome`：受保护属性是 `Protected`，在它的 `propstat` 里、status 之后带 `<D:error><D:cannot-modify-protected-property/></D:error>`（RFC 4918 §9.2.1、§14.22、§16；RFC 4331 §3/§4 用于 quota 属性）；其他结果是 `Status(..)`，产品自己的 403 也不带前置条件，并单独成一个 `propstat`。
- typed REPORT AST、Depth 默认/显式值、snapshot gate、requested-property-driven `version-tree`
  propstat、bounded `expand-property` traversal 与 VERSION-CONTROL plan/port/response。
- 已知 request grammar 直接遍历 `aster_forge_xml` 的 source-backed arena，不先重复 validation，也不复制整棵通用 DOM；需要持久化或回显的 owner/property 子树取成 `DavXmlFragment`（已校验的文本），不建树；`DavXmlElement` 只用于服务端自己组装的 XML。
- 通用解析、安全限制、namespace 和 reader/writer 由 `aster_forge_xml` 承担。
- DAV error、multistatus/propstat、dead property、supportedlock/lockdiscovery 和 DeltaV nested
  response grammar。
- 产品中立 backend contracts：`DavFileSystem` / `DavMetaData` 负责单资源 metadata 和 MKCOL；`DavMetaData` 是唯一的 metadata 模型，PROPFIND 的 `DavLivePropertyValueSnapshot::metadata` 返回同一个类型，`etag()` 返回 `DavEntityTag`：`DavEntityTag::new` 是强校验器，`DavEntityTag::weak` 是弱校验器；opaque 值不带引号和 `W/`，只接受 `etagc` 里的可见 ASCII（`%x21 / %x23-7E`），带引号的、已带 `W/` 的字符串和 obs-text 都在构造时被拒绝；`quoted()` 渲染 `"…"` 或 `W/"…"`。Forge 用同一种渲染处理 `ETag` 头、`DAV:getetag` 以及 `If-Match`（强比较，弱 current 不匹配）、`If-None-Match` 与 `If`（弱比较）、`If-Range`（强比较，弱 current 不匹配）（RFC 4918 §15.6、RFC 9110 §8.8.3）；不满足强验证器的验证值（如秒级精度的集合时间戳，RFC 9110 §8.8.1）必须用 `DavEntityTag::weak` 标弱（quota 是 live property，由 `DavLivePropertyValueSnapshot::quota` 提供），`DavDirectoryEnumerator` 负责 bounded page/cursor 枚举，`DavRepresentation` 负责同一版本的 metadata 与 full/range stream，`DavWriteSystem` 负责顺序提交和声明过的范围写入，`DavLockSystem` 负责锁持久化与冲突查询。
- `DavLockSystem` 的 `discover`、`discover_members` 和 conflict lookup 都返回 typed backend failure；产品 adapter 不得把查询失败降级成空锁集合，Forge 会让 `If`、mutation guard 和 `lockdiscovery` fail closed。
- `Depth: 1` PROPFIND 的锁可以每个请求只读一次：`member_locks(locks, collection)` 返回覆盖该集合或其直接成员的全部可见锁，`DavLock::covers` 再为每个成员选出适用的锁（RFC 4918 §6.1、§7.4）。
- Forge 没有读写 dead property 的 port。PROPPATCH 在产品自己的事务内写入，并用同一份 credentials 复核锁。产品在目录分页时已经拿到资源 id，应按 id 每页批量查询一次，不要再逐个解析路径。
- Actix transport 与 transport-neutral `http` 类型的显式转换。Actix 仍使用 `http 0.2` 而 Forge 公共模型使用 `http 1.x`，URI/header 跨版本转换保持显式边界。
- Actix adapter 在 handler 边界完成 header conversion、协议/后端错误响应和 HTTP ETag/`If` guard
  映射；method gate、lock guard、conditional planner 和 parent-collection
  guard 本身只返回紧凑的 typed error，不把 `HttpResponse` 放进 `Result` 的错误分支。这样不会为
  常规控制流错误引入 `Box<HttpResponse>` 堆分配，也不会扩大 async Future 的错误变体。
- OPTIONS、405、body-policy failure 和 download response 的 product-neutral response shell。
- resource-aware capability declaration/snapshot、RFC class 与扩展 prerequisite 校验、静态
  package/property/report descriptor、canonical `Allow`/`DAV`/`DASL`/`Accept-Patch` rendering
  和未知 method 的 target-first parsing。
- capability-driven live-property catalog、一次 batch value snapshot、RFC 4331 quota
  allprop/propname/explicit selection，以及 RFC 8144 preference planning。
- RFC 9110 partial PUT 默认拒绝与 typed range plan、RFC 5789 PATCH media-type dispatch，
  以及与二者分离的私有 `X-Update-Range` capability。

## XML 请求语义

所有受信任边界外的 WebDAV XML 先通过同一套大小、深度、DTD/ENTITY 和完整文档校验，再进入方法语义。语义层按 [RFC 4918 Section 17](https://www.rfc-editor.org/rfc/rfc4918.html#section-17) 处理扩展：只识别当前上下文规定的完整 QName；其他元素和属性连同未知元素的完整子树按不存在处理。未知元素即使位于 `DAV:` namespace 也不会因为 namespace 相同而自动成为协议控制，已知名称嵌套在未知子树中也不会被激活。

| 方法 | HTTP body | 根 QName | 已知直接控制 | 顺序与重复 |
| --- | --- | --- | --- | --- |
| PROPFIND | 缺省表示 `allprop`；空白或空根不等于缺省 | `DAV:propfind` | `propname`，`allprop` + 可选 `include`，或 `prop` | 控制顺序无关；selector 互斥，`include` 只能出现一次且必须与 `allprop` 组合 |
| PROPPATCH | 必须存在 | `DAV:propertyupdate` | 有序的 `set` / `remove`，每个 action 恰好一个 `DAV:prop` | action 按文档顺序保留；action 内重复 `prop` 拒绝；至少需要一个有效 property 操作 |
| LOCK acquire | 必须存在 | `DAV:lockinfo` | 一个 `lockscope`、一个 `locktype`、可选一个 `owner` | 控制顺序无关；重复或同时出现多个已知识别值时拒绝 |
| LOCK refresh | 必须缺省 | 无 | token 来自 `If` header | body presence 由 LOCK planner 区分 acquire 与 refresh |
| REPORT `version-tree` | 必须存在 | `DAV:version-tree` | 至多一个直接 `DAV:prop`，保留 ordered QName 选择 | 其他元素忽略；重复 `DAV:prop` 拒绝 |
| REPORT `expand-property` | 必须存在 | `DAV:expand-property` | 零个或多个 nested `DAV:property name namespace` | 非 `DAV:property` 子元素拒绝；缺少或非法 `name` 拒绝；深度/数量有界 |
| VERSION-CONTROL | 可缺省；存在时必须是 XML | `DAV:version-control` | RFC 3253 定义为 `ANY` | 安全、完整且根 QName 正确后保留扩展内容 |

结构化协议容器不接受额外字符数据。property-name 上下文只把元素 QName 作为属性名；直接字符数据会被视为非法 property value，而未知子元素仍按 RFC 4918 的完整子树忽略规则处理。`PROPPATCH set` 的 property value 和 LOCK `owner` 属于需要保留的内容，不应用这条 property-name 限制。

请求体最多 10,000 个元素、32 层。协议容器之间的空白只是排版；property value 和 `owner` 的每个字符都保留（RFC 4918 §4.3），comment 和 processing instruction 丢弃，继承来的 `xml:lang` 和用到的 namespace 声明写在根元素上。

### 存储客户端 XML

```rust
// PROPPATCH：直接存文本
let prop = DavProp {
    name: patch.property.name().to_owned(),
    prefix: patch.property.prefix().map(str::to_owned),
    namespace: patch.property.namespace().map(str::to_owned),
    xml: Some(patch.property.as_str().as_bytes().to_vec()),
};
// 放进响应（PROPFIND 由 Forge 完成；版本报告等由产品组装的地方用同一个函数）
let element = DavPropertyElement::from_stored(&prop);
// 存储属性的名字；空 namespace 表示没有
let name = DavRequestedProperty::from(&prop);
// LOCK owner：读不出来就省略，并记一条 WARN
let owner = DavXmlFragment::from_stored(stored_owner.as_bytes());
```

一个 dead property 的值要么是 XML，要么是文本，两种都合法。以该属性的名字为根的 XML 按存储的样子写出，前缀也是它自己的；其他值（例如产品通过自己的 API 存入的 `hello`）是文本，转义后写在属性名下面，XML 无法表示的字符换成 U+FFFD。名字或 namespace 不是合法 XML 的属性（例如产品 API 存入的 `my prop`）不会出现在 `allprop` 和 `propname` 里，每个进程记一次 WARN，日志不含名字和值。`from_stored` 的上限比请求体宽（100,000 个元素、128 层、10 MiB），按以前的上限存入的值仍然能读，响应也放得下。

DeltaV 语义以 [RFC 3253 Section 3.5](https://www.rfc-editor.org/rfc/rfc3253.html#section-3.5)、[Section 3.7](https://www.rfc-editor.org/rfc/rfc3253.html#section-3.7)、[Section 3.8](https://www.rfc-editor.org/rfc/rfc3253.html#section-3.8) 以及 mutation 方法对应的 [Sections 3.9–3.16](https://www.rfc-editor.org/rfc/rfc3253.html#section-3.9) 为准。`VERSION-CONTROL` 与两个 core REPORT 都使用 bounded XML body policy，因此 transport adapter 不会绕过产品提供的 XML 请求体上限。

产品负责：

- Basic/WebDAV account 认证与限流。
- principal、个人/团队 workspace scope 和 permission guard。
- 文件、目录、blob、quota、storage policy 和版本业务事务。
- dead property 和 lock 的具体持久化。
- 产品 audit action/detail、metrics label 和用户通知。
- 在 mutation 前提供 writer-authoritative 的 request-target `exists`、`ETag` 和
  `Last-Modified`。Forge 不替产品选择 reader/writer 一致性来源，也不把旧 metadata
  snapshot 当成事务保障。
- 实现 `DavCapabilityProvider` 和所选 package support traits，提供资源类型、权限投影、locking
  事实、当前目标的扩展 package 子集和独立兼容性开关；产品 handler 与响应层只消费 Forge
  snapshot。
- 实现 `DavLivePropertyProvider` 的 batch snapshot，提供请求真正需要的权威值；Forge 不接管
  quota、principal、sync token、dead property 或扩展属性的持久化。

## HTTP 与 WebDAV 条件请求

HTTP conditional planner 以 [RFC 9110 Section 13.2.2](https://www.rfc-editor.org/rfc/rfc9110.html#section-13.2.2)
为执行顺序：

1. `If-Match`，使用 RFC 9110 Section 8.8.3.2 的强比较。
2. 没有 `If-Match` 时执行 `If-Unmodified-Since`。
3. `If-None-Match`，使用弱比较；GET/HEAD 匹配返回 `304`，其他方法返回 `412`。
4. GET/HEAD 且没有 `If-None-Match` 时执行 `If-Modified-Since`。
5. 只有 GET 且前置条件会得到 `200` 时，才继续评估 `Range` / `If-Range`。HTTP-date 形式的 `If-Range`
   一律视为弱 validator（RFC 9110 §13.1.5、§8.8.2.2：planner 只知道修改时间，无法确认同一秒内没有
   两次修改），因此忽略 `Range` 并返回完整表示；只有强 entity-tag 精确匹配才返回 `206`。

日期字段遵循 RFC 9110 Section 13.1.3 和 13.1.4：非法 HTTP-date、日期列表或产品未提供
修改时间时忽略对应日期条件。Entity-tag 列表遵循 RFC 9110 Section 5.6.1.2：接收端容忍
有界数量的空成员；零成员 `If-Match` 条件为假，零成员 `If-None-Match` 条件为真；`*`
与其他 entity-tag 混用仍按 Section 13.1.1/13.1.2 视为非法。

WebDAV `If` 仍是独立的 RFC 4918 Section 10.4 条件。使用 `plan_conditionals` 或
`plan_conditionals_with_backends` 时，Forge 先解析并执行完整 tagged/untagged WebDAV
`If`，成功后再对 request target 执行 HTTP conditional planner。HTTP `If-Match`、
`If-None-Match` 不会被扩展成 Destination-specific header；COPY/MOVE destination 或其他
资源的 ETag/lock token 条件继续由 tagged WebDAV `If` 表达。

## 增量 Multi-Status

`DavMultiStatusWriter<W>` 是 PROPFIND、PROPPATCH、递归 mutation failure 和已支持 REPORT
共用的唯一 `<D:multistatus>` grammar。`dav_multistatus_bytes`、
`property_multistatus_response`、`mutation_multistatus_response` 和 `version_tree_response`
都是该 writer 的完整文档 convenience API，不维护第二套 element/order/namespace 逻辑。

大结果使用 `multistatus_stream_response`，把产品生成的
`Stream<Item = Result<DavMultiStatusItem, DavMultiStatusSourceError>>` 转为
`DavResponseBody::MultiStatus`。writer 逐 item 校验并输出，不要求 `Vec<DavMultiStatusItem>`
或完整 XML `Vec<u8>`；内存只保留当前 typed item、有界 XML writer 状态和有限 chunk 队列。
Actix feature 只把该 typed stream 转为 response body，不把 Actix 类型放进 core。

```rust
let limits = aster_forge_webdav::wire::multistatus::DavMultiStatusLimits::new(
    16 * 1024 * 1024, // maximum output bytes
    50_000,           // maximum response items
    512,              // maximum properties in one response item
    16 * 1024,        // maximum body chunk bytes
);
let response = aster_forge_webdav::wire::multistatus::multistatus_stream_response(items, limits)?;
```

`DavMultiStatusError` 保留 item/property/output limit、source backend failure、取消、XML 和
sink write failure 分类，并携带 `DavMultiStatusProgress`。stream 在取得第一个有效 item 前先
轮询 source，因此首项前的 backend failure 或 cancellation 明确标记为
`response_start = DavResponseStart::NotStarted`；一旦 body chunk 已交给 transport，后续错误标记为部分响应，只能
终止 stream。完整文档 helper 尚未交给 transport，调用方仍可在自己的 response boundary 映射
完整错误响应。

## 分页枚举与递归预算

目录遍历使用独立的 `DavDirectoryEnumerator`，不再通过 `DavFileSystem::read_dir` 返回一个可能
在创建 stream 前已经全量收集的伪流。产品 adapter 定义自己的 opaque associated cursor 和
page entry 类型；metadata 随 page entry 一起返回，允许产品批量查询，避免协议 contract 强制
逐 entry metadata N+1。page request 用枚举器解析出的 `Target` 指明集合；递归执行器
对每个要列的集合调用一次 `resolve(path)` 得到它，不是每页一次。

```rust
let mut state = aster_forge_webdav::methods::traversal::DavDirectoryPageState::new();
let limits = aster_forge_webdav::methods::traversal::DavDirectoryPageLimits::new(256, 10_000)?;
let page = aster_forge_webdav::methods::traversal::read_next_directory_page(
    &enumerator,
    &collection, // E::Target: the request's resolved target
    &mut state,
    256,
    limits,
    &cancellation,
)
.await?;
```

pager 在每次 backend call 前检查 `DavCancellation`，并强制：

- requested/page hard limit 和 maximum page count。
- 非空 continuation page。
- cursor 不得在任意后续 page 回环。
- `stable_key` 在页内和跨页严格递增，重复或倒序 page 不进入协议处理。
- invalid page、backend failure 或 cancellation 不推进已验证 cursor state；invalid page 会将
  pager 标记为终态，后续调用复用同一错误，不再重复请求相同 cursor。

pager 为终止性保留至多 `maximum_pages` 个 opaque cursor，并只复制每页最后一个 stable key；
它不会保存全部目录 entry。产品负责数据库 keyset/order contract 和 cursor 编码，Forge 不解析
cursor 内容。

深度 PROPFIND 和自定义遍历可以直接使用 `DavTraversalBudget`。递归 COPY、MOVE、DELETE 则使用
`execute_recursive_mutation`：Forge 持有受 hard limit 约束的工作队列和 collection frame，负责
稳定分页、post-order collection finalization、失败子树剪枝、兄弟继续、取消检查，以及 visited、
queued work、failure、depth 和 completed mutation 计数。取消只在仍有待执行步骤时生效：executor
先取出下一步再检查取消，已提交的最后一步按真实状态报告，不会被改报为 503（RFC 4918 §9.6、§13）。
文件替换 collection 时，先删除该 collection，再把文件写到同一成员的非 collection 路径
（`/to/` 对应 `/to`，RFC 4918 §9.8.4）。目录 entry、工作队列和 failure `Vec`
都有显式上限；精确上限可执行，上限加一会产生 typed stop，不会继续无界增长。

涉及 collection 的 COPY/MOVE 会先调用一次 `DavMutationPort::transfer_tree`，让 backend 用一个 commit
完成整棵树；它不受遍历上限约束。返回值决定后续行为：

- `Committed { destination_before }`：全部完成，`destination_before`（`Existence::Exists` 或 `Missing`）决定 204 或 201。
- `Declined`：什么都没有写，executor 改为逐节点执行，并按实际结果生成响应：全部成功为 201 或 204，部分失败为 207。
- `Err`：最终失败，之后不会执行任何步骤。commit 结果未知时必须返回 `Err`，不能返回 `Declined`，否则操作可能被执行两次。

backend 必须在第一次写入这棵树之前决定是否 `Declined`。缺少 lock token、destination 之下存在锁根（RFC 4918
§7.6）、COPY 会覆盖已有 collection（RFC 3253 §1.7）、树对单个事务过大，或者 backend 不支持整树操作时，都应
返回 `Declined`。`overwrite` 为 `DavOverwrite::Forbidden`（`Overwrite: F`）而事务内发现 destination 已存在时返回 412 错误（destination 就是 source 自己的 MOVE 除外，见下文的原地改名），这项检查在授权之后、所有 `Declined` 条件之前；destination 包含 source，或者 COPY 的 destination 就是 source 时，同样先返回 403，因为替换它会先删掉 source（§9.8.4、§9.9.3）。destination 在 source 之内，也就是它的父集合是 source 或 source 的后代时，也先返回 403：MOVE 会形成脱离根的环，COPY 会不断复制自己的结果（§9.8.3）。planner 只按文本比较路径，所以 backend 要在事务内按解析出的资源判断：不区分大小写或做 Unicode 归一化时，`/A/` 和 `/a/` 可能是同一个集合。判断所依据的祖先关系要锁住到 commit，否则两个并发的 MOVE 也能形成环。总是返回 `Declined` 的 backend 也必须做这些检查。

逐节点执行时，MOVE 的 `PrepareCollection` 同样拒绝位于 source 之内的 destination。COPY 的不能拒绝：`Depth: 0` COPY 把 `/a/` 复制到 `/a/x/` 是合法的，而这个步骤不知道 depth。

这些 403 唯一的例外是 MOVE 的 destination 用另一种写法（大小写或 Unicode 形式不同）指向 source 自己：这是原地改名，资源的 id、分享、版本和
属性都保留。handler 把这样的 destination 当作未映射（`destination_kind: None`、`destination_before: Existence::Missing`），所以
`Overwrite: F` 也会成功，响应为 201。source 及其父集合的锁照常检查，不满足就返回错误，不能 `Declined`；锁根在被移动资源
之内的锁会被删除，因为锁不随 MOVE 移动（§7.6）。路径文本相同仍是 403，COPY 到自己也是 403。

逐节点的每个 command 也带 `overwrite: DavOverwrite`。移动整棵树时，其中文件的
`Last-Modified` 也要更新，因为同一 URL 的值不能倒退（RFC 4918 §8.8）。`Depth: 0` COPY、DELETE 和不涉及
collection 的文件操作不调用 `transfer_tree`。

`DeleteCollection` 步骤只删除空集合。执行期间别人新增了成员时返回 409，什么都不删，祖先集合也会保留（RFC 4918 §9.6.1）。
“空”必须在事务内判断，并与新建成员使用同一把锁；集合自己的 dead property 和锁不算成员。

`PrepareCollection` 遇到已有的 destination 集合时，保留它和根在它上面的锁，但它最后只有 source 的
dead property：先删掉 destination 自己的，再复制 source 的。RFC 4918 §9.8.4、§9.9.3 先删除
destination，RFC 3253 §1.7 改为更新它，两种做法都不留旧的 dead property。

`DavMutationStepError` 不带 URL，只说失败属于步骤的哪一侧（`DavMutationTargetRole`），执行器按这一侧的
URL 报告（RFC 4918 §9.8.5、§9.9.4）：MOVE 中被锁的 source 成员出现在它的 source URL 下，被锁的
destination 出现在 destination URL 下。父集合算作它成员那一侧，删除步骤只有一个资源，两侧都指它；
`transfer_tree` 的两侧是它的两个根。只有一个失败且什么都没提交时，失败在 source（Request-URI）或
destination 上，就直接是整个请求的状态；其他情况是 207。

产品实现 `DavMutationPort`，但不向 Forge 暴露 ORM transaction 类型。每个 `execute` 调用就是
一个权威 commit boundary：产品在同一个 writer transaction 内重新锁定并读取受影响实体，重新
验证当前锁/token 条件，完成资源 mutation，销毁 DELETE/MOVE source 上 rooted locks，保留或重绑
destination lock scope，同步新旧实体的 `is_locked` 派生标记，然后只在 commit 成功后返回。
COPY 不复制 source lock；MOVE 不把 source rooted lock 搬到 destination。audit、event 和非权威
cache notification 在 commit 后发布，不参与协议成功判定。

```rust
use aster_forge_webdav::methods::mutation::{
    DavMutationCommand, DavMutationPort, DavMutationStepError, DavTreeTransfer,
    DavTreeTransferOutcome,
};

struct ProductMutationPort;

impl DavMutationPort for ProductMutationPort {
    async fn transfer_tree(
        &self,
        transfer: DavTreeTransfer<'_>,
    ) -> Result<DavTreeTransferOutcome, DavMutationStepError> {
        // This backend has no tree operation, but these checks are still its job:
        // 403 if the destination contains the source, is inside it, or is the source of a COPY
        // (a MOVE renames it),
        // 412 if `overwrite` is `DavOverwrite::Forbidden` and the destination exists.
        product_refuse_unsafe_transfer(transfer).await?;
        Ok(DavTreeTransferOutcome::Declined)
    }

    async fn execute(
        &self,
        command: DavMutationCommand,
    ) -> Result<(), DavMutationStepError> {
        // begin writer transaction
        // lock and reload source/destination rows
        // re-evaluate submitted lock tokens against current lock rows
        // apply command.step + rooted-lock cleanup/rebind + is_locked synchronization
        // commit, then publish non-authoritative observations
        product_atomic_commit(command).await
    }
}
# async fn product_refuse_unsafe_transfer(_: DavTreeTransfer<'_>) -> Result<(), DavMutationStepError> { Ok(()) }
# async fn product_atomic_commit(_: DavMutationCommand) -> Result<(), DavMutationStepError> { Ok(()) }
```

`DavMutationOutcome` 同时保留 typed resource failures、可选 stop 和 traversal progress。
`mutation_outcome_response` 统一生成 DELETE 204、COPY/MOVE 201/204、partial 207，以及在尚无
resource failure 时的 507/500；Drive 一类产品 adapter 不再维护自己的递归 status composer。

## Backend 与观测

产品应把已认证、已限定 workspace 的 adapter 交给协议层。backend 调用必须同步完成影响协议正确性的操作；quota、blob 引用、lock 持久化和必要的缓存失效不能依赖观测补写。

`observe` 模块只提供观测用的值类型（`DavEvent`、`DavOperation`、`DavEventOutcome`、`DavOperationObservations`、`DavStreamOutcome`、`DavProtocolFailureClass`），它不是 port：Forge 不发事件，也不调用产品的任何 sink。请求由产品的 handler 分派，所以由产品在请求结束时用 `DavEvent::completed(..)` 组装事件，再交给自己的 tracing、metrics 或审计。事件使用 transport-neutral `u16` 状态码，不包含请求正文、凭据、lock token 或 object key。

`DavOperationObservations` 中的 `None` 表示未采集，`Some(0)` 表示已采集且计数为零。`DavStreamOutcome` 区分 completed、cancelled、response start 前失败和 response start 后部分传输失败。按块统计传输量时，产品在交给 `put` / `patch` 的 `body_stream` 上 `inspect` 每个 chunk，仍是 O(chunk)。

产品自己的 sink 不能改变协议响应、quota、transaction、blob refcount、lock persistence、必要 audit 或缓存正确性；需要异步处理时用非阻塞的有界队列。

## 错误边界

- 协议输入错误使用 `DavProtocolError`，由 transport adapter 映射为 WebDAV 状态码和响应。
- 产品 adapter 把业务错误压缩为 `DavBackendErrorKind`；详细错误和产品文案留在产品日志与 API 边界。
- 配额超限用 `DavBackendErrorKind::QuotaExceeded`：PUT、PATCH、MKCOL 回 507，并带 `<D:error><D:quota-not-exceeded/></D:error>`；COPY/MOVE 的某一步用 `DavMutationStepError::from_backend` 报告时，在 207 对应成员的条目里带同一个前置条件，失败的是请求本身时就是这个 507（[RFC 4331 §6](https://www.rfc-editor.org/rfc/rfc4331#section-6)）；遍历时 enumerator 列某个成员目录返回的配额拒绝也一样。配额以外的服务端存储或资源上限（遍历上限、lock 元数据内存预算）用 `DavBackendErrorKind::StorageLimit`：回不带 RFC 4331 前置条件的普通 507（RFC 4918 §11.5），在 COPY/MOVE/DELETE 的 207 里也是对应成员 href 下的普通 507；它既不是 `DAV:quota-not-exceeded` 也不是 `DAV:sufficient-disk-space`。其他失败用 `Internal`（500）。没有「物理存储已满」的 kind（`DAV:sufficient-disk-space`）：目前没有 backend 把它报给 WebDAV（Drive 的 WebDAV 写入把所有 I/O 错误，包括磁盘满，都映射为同一个内部失败）。
- `DavReportPlanError` 区分未知 REPORT QName 与已知但当前资源未开放的 REPORT；产品通过
  `DavReportErrorResponsePolicy` 选择这两类错误的状态码、文案和响应 envelope，XML 错误仍由
  Forge 按协议分类生成响应。
- Forge 不直接返回产品 API envelope，也不依赖产品错误类型。

存储类失败的三种 kind：

| 产品侧原因 | kind | 响应 |
| --- | --- | --- |
| 配额拒绝 | `QuotaExceeded` | 507 + `DAV:quota-not-exceeded` |
| 遍历上限、lock/元数据预算 | `StorageLimit` | 普通 507 |
| 其他失败 | `Internal` | 500 |

### 属性内存预算与 PATCH 版本操作

VERSION-TREE 的 selector 复制预算使用调用方的 `DavReportLimits::maximum_input_bytes`；PROPFIND 使用共享 XML 默认输入上限。复制预算按每个 selector 的 namespace、local name 和 prefix 的 UTF-8 字节累计，重复的名字也计入，超限返回 `DavXmlError::TooLarge`。

`build_live_propfind_item` 和 `build_live_propfind_item_with_provider` 显式接收 `DavPropertyMaterializationLimits`；不保留套默认值的旧入口。默认值为每资源 64 MiB 的内容（名字、属性值、文本和存储的 XML）和 4096 个属性，调用方可按产品负载调整。预算在下一项属性组装前检查源值，并累计已保留的内容；超限返回 `DavLivePropertyError::LimitExceeded`。它独立于最终 `DavMultiStatusLimits` 的序列化配额。PROPFIND 和 version-tree selector 按 namespace/local name 去重，保留第一次出现的 lexical prefix；解析期复制的 selector 字节总量也受输入配额约束。LOCK owner 和一次 PROPPATCH 的全部 property value 取成文本后总共最多 10 MiB，包括从外层复制的 namespace 声明和 `xml:lang`，超出返回 413；属性显式覆盖或清空语言值时保持原有继承语义。

PATCH 执行与 PUT 相同的内容版本保护，禁止 immutable version 和未允许 checkout 的 checked-in 修改。Forge 不替产品执行版本落库、权限或审计。

## 测试要求

- 协议 crate 测试路径逃逸、encoded request 与 decoded canonical 变换边界、literal `%` / `%2F` /
  `%5C` / `%2E%2E` 名称、header grammar、同源 `Destination`、条件请求和 request-head 解析。
- fake backend 矩阵覆盖 ETag + lock token 联合解析、tagged lock root、父级锁、父集合、lock-null 文件创建，以及 metadata/open/finish 错误传播。
- XML 边界矩阵覆盖空体、QName 冲突、未知子树、重复/互斥控制、DTD/ENTITY、输入大小、元素数与深度精确临界、非法 UTF-8 和转义；存储值的往返、`xml:lang` 继承、复制声明的总量上限和文本值（`tests/xml/stored.rs`）。
- XML response 矩阵覆盖状态行、元素顺序、QName、namespace shadowing/undeclaration、锁字段、死属性的 XML 值和文本值，以及非法 writer model 与深度临界。
- transport body 测试（`tests/actix.rs`、`tests/axum.rs`，需启用对应 feature）必须覆盖恰好上限、上限 +1、上限 0、空 body、跨上限的分块流、`Empty` policy 的首个非空 chunk、真实读取失败、仅文本声称 length limit 的错误，以及 axum 上游 `Limited` 截断与最终 400/413/415 状态。
- 产品仓库保留真实认证、数据库、存储、quota、audit、能力 provider 和客户端集成测试。
- capability 测试必须覆盖全部 resource state、GET/HEAD 规范化、Class 1/2/3 独立关系、locking、
  22 个 RFC package、DeltaV prerequisite、SEARCH/DASL、兼容性 headers、未知 method，以及
  OPTIONS/405/dispatch/body/property/report 使用同一 snapshot 的一致性。
- live-property 测试必须覆盖 allprop/include/propname/explicit prop、200/404 分组、prefix 保留、
  provider 每资源只调用一次、quota 无限与 collection required value、发现属性生成和畸形产品值。
- 写入能力测试必须覆盖 partial PUT 默认拒绝、Content-Range 全部边界、强 If-Match、
  sabre/dav PATCH 的 media type（含参数即 415）、Accept-Patch、产品 patch 格式被拒绝、
  未实现范围写的部分更新被拒绝，以及实际 stream 长度由 Forge 核验。
- backend port 测试必须覆盖 full/range exact length、open failure、length drift、empty body 不打开 stream、顺序 finish/abort 和显式 random write。
- observation 测试必须覆盖所有可选计数、未采集与零的区别、cancellation、response-started failure，以及 observer 缺失/失败不影响完成结果。
- Multi-Status 测试必须覆盖 property/status grammar、item/property/byte/chunk 精确边界、空文档、
  source backend failure、首项前后 cancellation、sink 在首字节前后失败，以及 Actix stream
  conversion。
- directory pager 测试必须覆盖空 final page、非空 continuation、cursor cycle、页内与跨页重复/
  倒序、page hard limit、backend failure，以及取消后不再请求下一页。
- traversal budget 测试必须覆盖 visited/work/failure/depth 的精确上限和超限、取消、partial
  execution progress 与无额外 work storage 的值语义。
- DeltaV 测试必须覆盖 VERSION-CONTROL absent/valid/extension/invalid/XXE、versionable/checked-in/
  checked-out/immutable/collection/unmapped planner、version-tree default/explicit property selection
  与 lexical QName、success/missing/unknown/backend propstat、predecessor/successor/checkout href
  sets、expand-property nested success/missing href/cycle/depth/item/byte/cancellation/backend failure、
  REPORT default/explicit Depth、known-but-unavailable 与 unknown report，以及 OPTIONS/405/dispatch/
  body/property/report one-snapshot consistency。
- recursive mutation executor 测试必须覆盖 COPY/MOVE/DELETE、file/collection、post-order
  namespace consistency、首/尾/all-child failure、兄弟继续、实际 affected href 与独立 lock-root
  href、exact/+1 directory/work/failure/depth limits，以及 response start 前后的取消语义。
- Litmus、rclone、curl、cadaver 兼容测试仍应针对具体产品 server 运行，因为它们验证的是协议层和产品 adapter 的组合结果。

## 参考项目

- AsterDrive：`src/webdav/` 保留产品 adapter；`tests/webdav/` 和 WebDAV compatibility workflow 验证完整产品行为。
