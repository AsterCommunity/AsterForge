import { existsSync, readFileSync } from 'node:fs'
import { dirname, join, resolve } from 'node:path'
import { fileURLToPath } from 'node:url'
import { defineConfig } from 'astro/config'
import sitemap from '@astrojs/sitemap'
import starlight from '@astrojs/starlight'
import starlightCopyButton from 'starlight-copy-button'
import starlightLinksValidator from 'starlight-links-validator'
import starlightLlmsTxt from 'starlight-llms-txt'
import starlightScrollToTop from 'starlight-scroll-to-top'
import { allCrates, crateLayers, guideLink } from './src/lib/crates'

const SITE_URL = 'https://forge.docs.astercosm.com'
const ZH_SITE_DESCRIPTION =
	'AsterForge 开发文档，覆盖 Aster 产品共用运行时地基、component 接入、共享 schema/store、功能开关、测试要求和参考项目。'

const docsRoot = dirname(fileURLToPath(import.meta.url))
const repoRoot = resolve(docsRoot, '..')
const contentRoot = join(docsRoot, 'src', 'content', 'docs')

type SidebarItem = {
	label: string
	translations?: Record<string, string>
	link?: string
	collapsed?: boolean
	items?: SidebarItem[]
}

/**
 * crate 清单（src/lib/crates.ts）必须与 Cargo workspace 成员一一对应，且声明有指南的 crate 必须有页面。
 * 新增或删除 crate 时漏改清单直接让构建失败，而不是让总览页和 docs.rs 链接悄悄过期。
 */
function assertCrateListMatchesWorkspace() {
	const manifest = readFileSync(join(repoRoot, 'Cargo.toml'), 'utf8')
	const membersBlock = manifest.match(/^members\s*=\s*\[([\s\S]*?)\]/m)?.[1]
	if (!membersBlock) throw new Error('Cannot read [workspace] members from Cargo.toml')

	const workspaceCrates = [...membersBlock.matchAll(/"([^"]+)"/g)]
		.map(([, member]) => readFileSync(join(repoRoot, member, 'Cargo.toml'), 'utf8'))
		.map((crateManifest) => crateManifest.match(/^name\s*=\s*"([^"]+)"/m)?.[1])
		.filter((name): name is string => Boolean(name?.startsWith('aster_forge_')))
		.sort()
	const listed = allCrates.map((crate) => crate.name).sort()

	const missing = workspaceCrates.filter((name) => !listed.includes(name))
	const stale = listed.filter((name) => !workspaceCrates.includes(name))
	if (missing.length || stale.length || new Set(listed).size !== listed.length) {
		throw new Error(
			`src/lib/crates.ts is out of sync with the Cargo workspace. Missing: [${missing.join(', ')}]; not in workspace: [${stale.join(', ')}]`
		)
	}

	for (const crate of allCrates) {
		const page = join(contentRoot, 'crates', `${crate.name}.md`)
		if (crate.guide !== existsSync(page)) {
			throw new Error(`${crate.name}: guide=${crate.guide} but ${page} ${crate.guide ? 'is missing' : 'exists'}`)
		}
	}
}

function assertUniqueSidebarLinks<T extends SidebarItem[]>(sidebar: T): T {
	const seen = new Map<string, string>()

	function visit(items: SidebarItem[] | undefined, section: string) {
		for (const item of items ?? []) {
			if (item.link && !item.link.startsWith('http')) {
				const previous = seen.get(item.link)
				if (previous) {
					throw new Error(`Duplicate sidebar link: ${item.link} appears in both "${previous}" and "${section}"`)
				}
				seen.set(item.link, section)
			}
			visit(item.items, `${section} / ${item.label}`)
		}
	}

	for (const group of sidebar) {
		visit(group.items, group.label)
	}

	return sidebar
}

assertCrateListMatchesWorkspace()

const sidebar = assertUniqueSidebarLinks([
	{
		label: '开始',
		translations: { en: 'Start' },
		collapsed: false,
		items: [
			{ label: '接入总览', translations: { en: 'Overview' }, link: '/guide/' },
			{
				label: '新项目接入',
				translations: { en: 'New Project Integration' },
				link: '/guide/new-project-integration/'
			},
			{
				label: '接入原则',
				translations: { en: 'Integration Principles' },
				link: '/guide/integration-principles/'
			},
			{ label: '参考项目', translations: { en: 'Reference Projects' }, link: '/guide/reference-projects/' },
			{ label: '部署时钟', translations: { en: 'Deployment Clock' }, link: '/guide/deployment-clock/' }
		]
	},
	{
		label: 'RFC',
		translations: { en: 'RFCs' },
		collapsed: true,
		items: [
			{ label: 'RFC 流程与列表', translations: { en: 'Process and Index' }, link: '/rfcs/' },
			{
				label: '0001 Crate 分层与领域自有表',
				translations: { en: '0001 Crate Layers and Domain-Owned Tables' },
				link: '/rfcs/0001-crate-layers-and-domain-owned-tables/'
			},
			{
				label: '0002 Crate 测试计划',
				translations: { en: '0002 Crate Test Plans' },
				link: '/rfcs/0002-crate-test-plans/'
			},
			{
				label: '0003 TLS 后端与加密实现',
				translations: { en: '0003 TLS Backends and Crypto Provider' },
				link: '/rfcs/0003-tls-backends-and-crypto-provider/'
			},
			{
				label: '0004 公开路径与模块布局',
				translations: { en: '0004 Public Paths and Module Layout' },
				link: '/rfcs/0004-public-paths-and-module-layout/'
			}
		]
	},
	{
		label: '合同与记录',
		translations: { en: 'Contracts and Records' },
		collapsed: true,
		items: [
			{ label: 'Aster Metrics v1', link: '/guide/metrics-profile/' },
			{ label: '接入成本', translations: { en: 'Adoption Cost' }, link: '/adoption-cost/' },
			{
				label: '2026-11 依赖维护',
				translations: { en: '2026-11 Dependency Maintenance' },
				link: '/guide/dependency-update-2026-11/'
			}
		]
	},
	{
		label: 'Crates',
		collapsed: false,
		items: [
			{ label: 'Crate 总览与 API 参考', translations: { en: 'Overview and API Reference' }, link: '/crates/' },
			// The sidebar stops at layers; domain groups are shown on the crate index page instead.
			...crateLayers.map((layer) => ({
				label: layer.label,
				translations: layer.translations,
				collapsed: true,
				items: layer.groups
					.flatMap((group) => group.crates)
					.filter((crate) => crate.guide)
					.map((crate) => ({ label: crate.label, link: guideLink(crate.name) }))
			}))
		]
	}
])

// VitePress 时代的公开地址。目录路由由 GitHub Pages 自动补斜杠；这里只列路径真正变了的入口。
// /crates/rustdoc/<crate>/... 深链由 404 页转到 docs.rs（见 src/routeMiddleware.ts）。
const redirects = {
	'/crates/rustdoc': '/crates/'
}

export default defineConfig({
	site: SITE_URL,
	build: { format: 'directory' },
	trailingSlash: 'always',
	redirects,
	integrations: [
		starlight({
			title: 'AsterForge',
			description: ZH_SITE_DESCRIPTION,
			plugins: [
				starlightCopyButton({
					label: '复制本页 / Copy page',
					successLabel: '已复制 / Copied',
					errorLabel: '复制失败 / Copy failed',
					stateDuration: 1800,
					iconOnly: true
				}),
				starlightLinksValidator({ errorOnRelativeLinks: false }),
				starlightLlmsTxt(),
				starlightScrollToTop({
					position: 'right',
					tooltipText: {
						'zh-CN': '返回顶部',
						en: 'Scroll to top'
					},
					smoothScroll: true,
					threshold: 300,
					borderRadius: '50',
					showProgressRing: true,
					progressRingColor: 'var(--sl-color-accent)',
					showOnHomepage: true
				})
			],
			logo: {
				src: './src/assets/forge-mark.svg'
			},
			social: [{ icon: 'github', label: 'GitHub', href: 'https://github.com/AsterCommunity/AsterForge' }],
			defaultLocale: 'root',
			locales: {
				root: { label: '简体中文', lang: 'zh-CN' },
				en: { label: 'English', lang: 'en' }
			},
			editLink: {
				baseUrl: 'https://github.com/AsterCommunity/AsterForge/edit/master/docs/'
			},
			lastUpdated: true,
			routeMiddleware: './src/routeMiddleware.ts',
			customCss: ['./src/styles/custom.css'],
			expressiveCode: {
				themes: ['vitesse-dark', 'vitesse-light']
			},
			components: {
				Head: './src/components/Head.astro',
				Header: './src/components/Header.astro',
				PageFrame: './src/components/PageFrame.astro'
			},
			head: [
				{ tag: 'meta', attrs: { name: 'theme-color', content: '#0F766E' } },
				{ tag: 'link', attrs: { rel: 'icon', type: 'image/svg+xml', href: '/favicon.svg' } },
				{ tag: 'meta', attrs: { name: 'twitter:card', content: 'summary' } }
			],
			sidebar
		}),
		sitemap()
	]
})
