/** 顶部导航数据。站内链接与 Astro 的 directory + trailingSlash 路由保持一致。 */
export type NavItem = { label: string; link: string }
export type NavEntry = NavItem | { label: string; items: NavItem[] }

const zhNav: NavEntry[] = [
	{ label: '首页', link: '/' },
	{
		label: '指南',
		items: [
			{ label: '接入总览', link: '/guide/' },
			{ label: '新项目接入', link: '/guide/new-project-integration/' },
			{ label: '接入原则', link: '/guide/integration-principles/' },
			{ label: '参考项目', link: '/guide/reference-projects/' }
		]
	},
	{ label: 'Crate 与 API', link: '/crates/' }
]

const enNav: NavEntry[] = [
	{ label: 'Home', link: '/en/' },
	{
		label: 'Guide',
		items: [
			{ label: 'Overview', link: '/en/guide/' },
			{ label: 'New Project Integration', link: '/en/guide/new-project-integration/' },
			{ label: 'Integration Principles', link: '/en/guide/integration-principles/' },
			{ label: 'Reference Projects', link: '/en/guide/reference-projects/' }
		]
	},
	{ label: 'Crates and API', link: '/en/crates/' }
]

export function getNav(locale: string | undefined): NavEntry[] {
	return locale === 'en' ? enNav : zhNav
}

/** 把链接规范成可比较的路径形式。 */
function normalize(path: string): string {
	return path.length > 1 ? path.replace(/\/+$/, '') : path
}

/** 当前页面是否命中该链接。 */
export function isActiveLink(currentPath: string, link: string): boolean {
	return normalize(currentPath) === normalize(link)
}
