/**
 * The Forge crate list shared by the sidebar, the crate index page and the docs.rs links, grouped by RFC 0001 layer (L2 further by business domain), matching the README's Crates section.
 * 新增 workspace crate 时在这里登记；astro.config.mts 会对照 Cargo workspace 校验，漏登记直接构建失败。
 */
export type ForgeCrate = {
	/** crates.io / docs.rs 上的包名 */
	name: string
	/** 侧边栏标签 */
	label: string
	/** 是否有 /crates/<name>/ 接入指南页 */
	guide: boolean
}

export type ForgeCrateGroup = {
	label: string
	translations: { en: string }
	crates: ForgeCrate[]
}

/** One RFC 0001 layer; L2 is grouped by business domain, the other layers by purpose. */
export type ForgeCrateLayer = {
	label: string
	translations: { en: string }
	/** The one-line description under the layer heading on the index page */
	description: string
	descriptionTranslations: { en: string }
	groups: ForgeCrateGroup[]
}

export const crateLayers: ForgeCrateLayer[] = [
	{
		label: '业务领域（L2）',
		translations: { en: 'Business domains (L2)' },
		description: '拥有自己的表、产品通过意图 API 使用的领域 crate。',
		descriptionTranslations: { en: 'Domain crates that own their tables; products use them through intent APIs.' },
		groups: [
			{
				label: '身份与认证',
				translations: { en: 'Identity and authentication' },
				crates: [{ name: 'aster_forge_auth', label: 'Auth', guide: true }]
			},
			{
				label: '邮件',
				translations: { en: 'Mail' },
				crates: [{ name: 'aster_forge_mail', label: 'Mail', guide: true }]
			},
			{
				label: '审计',
				translations: { en: 'Audit' },
				crates: [{ name: 'aster_forge_audit', label: 'Audit', guide: true }]
			},
			{
				label: '文件协议',
				translations: { en: 'File protocols' },
				crates: [{ name: 'aster_forge_webdav', label: 'WebDAV', guide: true }]
			}
		]
	},
	{
		label: '基础设施（L1）',
		translations: { en: 'Infrastructure (L1)' },
		description: '产品以组件形式注册的运行时机制和外部认证协议驱动；runtime、tasks 和 config 拥有各自的表。',
		descriptionTranslations: {
			en: 'Runtime mechanisms that products register as components, plus the external-auth protocol drivers; runtime, tasks and config own their tables.'
		},
		groups: [
			{
				label: '运行时与配置',
				translations: { en: 'Runtime and configuration' },
				crates: [
					{ name: 'aster_forge_runtime', label: 'Runtime', guide: true },
					{ name: 'aster_forge_config', label: 'Config', guide: true },
					{ name: 'aster_forge_config_macros', label: 'Config macros', guide: false },
					{ name: 'aster_forge_tasks', label: 'Tasks', guide: true }
				]
			},
			{
				label: '缓存与事件',
				translations: { en: 'Cache and events' },
				crates: [
					{ name: 'aster_forge_cache', label: 'Cache', guide: true },
					{ name: 'aster_forge_events', label: 'Events', guide: true }
				]
			},
			{
				label: '遥测',
				translations: { en: 'Telemetry' },
				crates: [
					{ name: 'aster_forge_metrics', label: 'Metrics', guide: true },
					{ name: 'aster_forge_observability', label: 'Observability', guide: true }
				]
			},
			{
				label: '外部认证',
				translations: { en: 'External authentication' },
				crates: [
					{ name: 'aster_forge_external_auth', label: 'External auth', guide: true },
					{ name: 'aster_forge_oauth', label: 'OAuth / OIDC', guide: true }
				]
			},
			{
				label: '云文件平台适配',
				translations: { en: 'Cloud files platform adapters' },
				crates: [
					{ name: 'aster_forge_cloud_files_linux', label: 'Cloud files Linux', guide: true },
					{ name: 'aster_forge_cloud_files_windows', label: 'Cloud files Windows', guide: true },
					{ name: 'aster_forge_cloud_files_macos_bridge', label: 'Cloud files macOS bridge', guide: true }
				]
			}
		]
	},
	{
		label: '原语（L0）',
		translations: { en: 'Primitives (L0)' },
		description: '不依赖其他 Forge 基础设施的基础构件；db 和 db_migration 只提供机制，不拥有表。',
		descriptionTranslations: {
			en: 'Building blocks that know no other Forge infrastructure; db and db_migration provide mechanisms only and own no tables.'
		},
		groups: [
			{
				label: '数据',
				translations: { en: 'Data' },
				crates: [
					{ name: 'aster_forge_db', label: 'Database', guide: true },
					{ name: 'aster_forge_db_migration', label: 'Database migration', guide: true }
				]
			},
			{
				label: '传输与加密',
				translations: { en: 'Transport and crypto' },
				crates: [
					{ name: 'aster_forge_http', label: 'HTTP', guide: true },
					{ name: 'aster_forge_tls', label: 'TLS provider', guide: true },
					{ name: 'aster_forge_redis', label: 'Redis', guide: true },
					{ name: 'aster_forge_crypto', label: 'Crypto', guide: true }
				]
			},
			{
				label: '通用',
				translations: { en: 'General' },
				crates: [
					{ name: 'aster_forge_utils', label: 'Utils', guide: true },
					{ name: 'aster_forge_logging', label: 'Logging', guide: true },
					{ name: 'aster_forge_api', label: 'API', guide: true },
					{ name: 'aster_forge_api_docs_macros', label: 'API docs macros', guide: true },
					{ name: 'aster_forge_macros', label: 'Declarative macros', guide: true },
					{ name: 'aster_forge_validation', label: 'Validation', guide: true },
					{ name: 'aster_forge_xml', label: 'XML', guide: true },
					{ name: 'aster_forge_process', label: 'Process', guide: true },
					{ name: 'aster_forge_panic', label: 'Panic', guide: true },
					{ name: 'aster_forge_alloc', label: 'Alloc', guide: true },
					{ name: 'aster_forge_storage_core', label: 'Storage core', guide: true },
					{ name: 'aster_forge_file_classification', label: 'File classification', guide: true },
					{ name: 'aster_forge_cloud_files_core', label: 'Cloud files core', guide: true }
				]
			}
		]
	},
	{
		label: '组合（L3）与测试支持',
		translations: { en: 'Compositions (L3) and test support' },
		description: '组合多个领域的适配层；aster_forge_test 不属于任何层，只作 dev-dependency。',
		descriptionTranslations: {
			en: 'Adapters that combine several domains; aster_forge_test is outside the layers and only a dev-dependency.'
		},
		groups: [
			{
				label: '组合（L3）',
				translations: { en: 'Compositions (L3)' },
				crates: [{ name: 'aster_forge_middleware', label: 'Middleware', guide: true }]
			},
			{
				label: '测试支持',
				translations: { en: 'Test support' },
				crates: [{ name: 'aster_forge_test', label: 'Test', guide: true }]
			}
		]
	}
]

export const allCrates: ForgeCrate[] = crateLayers.flatMap((layer) => layer.groups.flatMap((group) => group.crates))

export function docsRsUrl(name: string): string {
	return `https://docs.rs/${name}`
}

export function guideLink(name: string): string {
	return `/crates/${name}/`
}
