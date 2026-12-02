import { defineRouteMiddleware } from '@astrojs/starlight/route-data'
import { extractDescriptionFromMarkdown } from './lib/extract-description.mjs'

// 旧站地址兜底，只在 404 页运行：
// - /crates/rustdoc/<crate>/... 曾是自建 rustdoc（#160 起改由 docs.rs 托管），转到 docs.rs 同一路径；
// - VitePress 时代的 /x.html 地址转到对应目录路由。
const LEGACY_404_REDIRECT = `(() => {
  const path = location.pathname
  const source = path.match(/^\\/crates\\/rustdoc\\/src\\/(aster_forge_\\w+)\\/(.*)$/)
  if (source) {
    location.replace('https://docs.rs/' + source[1] + '/latest/src/' + source[1] + '/' + source[2])
    return
  }
  const api = path.match(/^\\/crates\\/rustdoc\\/(aster_forge_\\w+)\\/(.*)$/)
  if (api) {
    location.replace('https://docs.rs/' + api[1] + '/latest/' + api[1] + '/' + api[2])
    return
  }
  if (path.startsWith('/crates/rustdoc/')) {
    location.replace('/crates/')
    return
  }
  const html = path.match(/^(\\/.+?)(?:\\/index)?\\.html$/)
  if (html) location.replace(html[1] + '/' + location.hash)
})()`

// Starlight 的 head 去重保留先出现的条目，所以要替换已有 meta 而不是 push 新的
function upsertMeta(head, key, content) {
	const [attr, value] = key
	const existing = head.find((entry) => entry.tag === 'meta' && entry.attrs?.[attr] === value)
	if (existing) {
		existing.attrs.content = content
	} else {
		head.push({ tag: 'meta', attrs: { [attr]: value, content } })
	}
}

export const onRequest = defineRouteMiddleware((context) => {
	const { entry, head, locale } = context.locals.starlightRoute

	if (entry.id === '404' || entry.id === 'en/404') {
		head.push({ tag: 'meta', attrs: { name: 'robots', content: 'noindex, nofollow' } })
		head.push({ tag: 'script', attrs: {}, content: LEGACY_404_REDIRECT })
		return
	}

	// frontmatter 没写 description 时，从 markdown 正文推断
	if (!entry.data.description) {
		const inferred = extractDescriptionFromMarkdown(entry.body ?? '')
		if (inferred) {
			upsertMeta(head, ['name', 'description'], inferred)
			upsertMeta(head, ['property', 'og:description'], inferred)
			upsertMeta(head, ['name', 'twitter:description'], inferred)
		}
	}

	const isEn = locale === 'en'
	head.push({
		tag: 'meta',
		attrs: { property: 'og:locale:alternate', content: isEn ? 'zh_CN' : 'en_US' }
	})
})
