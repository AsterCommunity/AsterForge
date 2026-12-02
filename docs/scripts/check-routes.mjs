// 构建后检查 dist：每个内容页（含 en 回退页）都生成了路由、站内 href 全部可解析、
// VitePress 时代的公开地址仍可达、每个 crate 都链到 docs.rs。
// starlight-links-validator 只校验 Markdown 链接；导航、侧边栏和组件输出的链接靠这里兜底。
import { existsSync, readdirSync, readFileSync } from 'node:fs'
import { dirname, join, relative, resolve, sep } from 'node:path'
import { fileURLToPath } from 'node:url'

const docsRoot = resolve(dirname(fileURLToPath(import.meta.url)), '..')
const dist = join(docsRoot, 'dist')
const contentRoot = join(docsRoot, 'src', 'content', 'docs')
const errors = []

if (!existsSync(dist)) {
	console.error('dist/ is missing; run `astro build` first')
	process.exit(1)
}

function walk(dir, predicate) {
	return readdirSync(dir, { withFileTypes: true }).flatMap((entry) => {
		const path = join(dir, entry.name)
		if (entry.isDirectory()) return walk(path, predicate)
		return predicate(path) ? [path] : []
	})
}

function routeOf(contentFile) {
	const slug = relative(contentRoot, contentFile)
		.split(sep)
		.join('/')
		.replace(/\.mdx?$/, '')
		.replace(/(^|\/)index$/, '')
	return slug ? `/${slug}/` : '/'
}

/** 按 GitHub Pages 的解析规则判断一个站内路径是否可达。 */
function resolves(pathname) {
	const decoded = decodeURIComponent(pathname)
	const target = join(dist, decoded)
	if (decoded.endsWith('/')) return existsSync(join(target, 'index.html'))
	return existsSync(target) || existsSync(`${target}.html`) || existsSync(join(target, 'index.html'))
}

// 1. 每个内容页在两个语言下都有路由（en 缺页时 Starlight 生成回退页）
const contentFiles = walk(contentRoot, (path) => /\.mdx?$/.test(path))
const routes = new Set()
for (const file of contentFiles) {
	const route = routeOf(file)
	routes.add(route)
	if (!route.startsWith('/en/')) routes.add(route === '/' ? '/en/' : `/en${route}`)
}
for (const route of routes) {
	if (!resolves(route)) errors.push(`missing page for route ${route}`)
}

// 2. VitePress 时代的地址（cleanUrls 无尾斜杠、/guide/index、/en/index、自建 rustdoc 入口）
const legacyUrls = [
	'/guide/index',
	'/en/index',
	'/crates/rustdoc/',
	...contentFiles.map(routeOf).filter((route) => route !== '/' && route !== '/en/').map((route) => route.slice(0, -1))
]
for (const url of legacyUrls) {
	if (!resolves(url)) errors.push(`legacy URL no longer resolves: ${url}`)
}

// 3. dist 中所有站内 href/src 可解析
const htmlFiles = walk(dist, (path) => path.endsWith('.html'))
const attr = /\s(?:href|src)="(\/[^"#?]*)(?:[#?][^"]*)?"/g
for (const file of htmlFiles) {
	const html = readFileSync(file, 'utf8')
	for (const [, pathname] of html.matchAll(attr)) {
		if (pathname.startsWith('//')) continue
		if (!resolves(pathname)) errors.push(`${relative(dist, file)} links to missing ${pathname}`)
	}
}

// 4. API 参考指向 docs.rs：总览页列出每个 workspace crate，每个 crate 指南页带自己的 docs.rs 链接
const crateList = readFileSync(join(docsRoot, 'src', 'lib', 'crates.ts'), 'utf8')
const crateNames = [...crateList.matchAll(/name: '(aster_forge_\w+)'/g)].map(([, name]) => name)
for (const overview of ['crates/index.html', 'en/crates/index.html']) {
	const html = readFileSync(join(dist, overview), 'utf8')
	for (const name of crateNames) {
		if (!html.includes(`href="https://docs.rs/${name}"`)) errors.push(`${overview} lacks the docs.rs link for ${name}`)
	}
}
for (const file of walk(join(contentRoot, 'crates'), (path) => path.endsWith('.md'))) {
	const name = file.split(sep).pop().replace(/\.md$/, '')
	const html = readFileSync(join(dist, 'crates', name, 'index.html'), 'utf8')
	if (!html.includes(`href="https://docs.rs/${name}"`)) errors.push(`crates/${name}/ lacks its docs.rs link`)
}
if (htmlFiles.some((file) => readFileSync(file, 'utf8').includes('/crates/rustdoc/aster_forge_'))) {
	errors.push('a page still links to the removed self-hosted rustdoc')
}

// 5. 404 页把旧 rustdoc 深链转到 docs.rs
if (!readFileSync(join(dist, '404.html'), 'utf8').includes('https://docs.rs/')) {
	errors.push('404.html lacks the legacy rustdoc redirect')
}

if (errors.length) {
	console.error(`Route check failed (${errors.length}):\n${errors.map((error) => `  - ${error}`).join('\n')}`)
	process.exit(1)
}
console.log(
	`Route check passed: ${routes.size} page routes, ${legacyUrls.length} legacy URLs, ${htmlFiles.length} HTML files, ${crateNames.length} crates linked to docs.rs`
)
