/**
 * Forge crate 清单：侧边栏、crate 总览页和 docs.rs 链接共用这一份数据。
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

export const crateGroups: ForgeCrateGroup[] = [
	{
		label: '运行时内核',
		translations: { en: 'Runtime kernel' },
		crates: [
			{ name: 'aster_forge_runtime', label: 'Runtime', guide: true },
			{ name: 'aster_forge_process', label: 'Process', guide: true },
			{ name: 'aster_forge_config', label: 'Config', guide: true },
			{ name: 'aster_forge_config_macros', label: 'Config macros', guide: false },
			{ name: 'aster_forge_logging', label: 'Logging', guide: true },
			{ name: 'aster_forge_metrics', label: 'Metrics', guide: true },
			{ name: 'aster_forge_panic', label: 'Panic', guide: true },
			{ name: 'aster_forge_alloc', label: 'Alloc', guide: true }
		]
	},
	{
		label: 'Web 与 API',
		translations: { en: 'Web and API' },
		crates: [
			{ name: 'aster_forge_api', label: 'API', guide: true },
			{ name: 'aster_forge_api_docs_macros', label: 'API docs macros', guide: true },
			{ name: 'aster_forge_middleware', label: 'Middleware', guide: true },
			{ name: 'aster_forge_observability', label: 'Observability', guide: true },
			{ name: 'aster_forge_external_auth', label: 'External auth', guide: true },
			{ name: 'aster_forge_http', label: 'HTTP', guide: true },
			{ name: 'aster_forge_tls', label: 'TLS provider', guide: true },
			{ name: 'aster_forge_webdav', label: 'WebDAV', guide: true }
		]
	},
	{
		label: '数据、协调与后台任务',
		translations: { en: 'Data, coordination and background work' },
		crates: [
			{ name: 'aster_forge_db', label: 'Database', guide: true },
			{ name: 'aster_forge_db_migration', label: 'Database migration', guide: true },
			{ name: 'aster_forge_redis', label: 'Redis', guide: true },
			{ name: 'aster_forge_cache', label: 'Cache', guide: true },
			{ name: 'aster_forge_events', label: 'Events', guide: true },
			{ name: 'aster_forge_tasks', label: 'Tasks', guide: true },
			{ name: 'aster_forge_mail', label: 'Mail', guide: true },
			{ name: 'aster_forge_audit', label: 'Audit', guide: true }
		]
	},
	{
		label: '存储与领域无关辅助',
		translations: { en: 'Storage and domain-neutral helpers' },
		crates: [
			{ name: 'aster_forge_cloud_files_core', label: 'Cloud files core', guide: true },
			{ name: 'aster_forge_cloud_files_linux', label: 'Cloud files Linux', guide: true },
			{ name: 'aster_forge_cloud_files_macos_bridge', label: 'Cloud files macOS bridge', guide: true },
			{ name: 'aster_forge_cloud_files_windows', label: 'Cloud files Windows', guide: true },
			{ name: 'aster_forge_storage_core', label: 'Storage core', guide: true },
			{ name: 'aster_forge_file_classification', label: 'File classification', guide: true }
		]
	},
	{
		label: '工具类',
		translations: { en: 'Utilities' },
		crates: [
			{ name: 'aster_forge_macros', label: 'Declarative macros', guide: true },
			{ name: 'aster_forge_crypto', label: 'Crypto', guide: true },
			{ name: 'aster_forge_utils', label: 'Utils', guide: true },
			{ name: 'aster_forge_validation', label: 'Validation', guide: true },
			{ name: 'aster_forge_xml', label: 'XML', guide: true }
		]
	},
	{
		label: '认证与测试',
		translations: { en: 'Authentication and testing' },
		crates: [
			{ name: 'aster_forge_auth', label: 'Local session auth', guide: true },
			{ name: 'aster_forge_test', label: 'Test', guide: true }
		]
	}
]

export const allCrates: ForgeCrate[] = crateGroups.flatMap((group) => group.crates)

export function docsRsUrl(name: string): string {
	return `https://docs.rs/${name}`
}

export function guideLink(name: string): string {
	return `/crates/${name}/`
}
