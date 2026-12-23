// Only target-side access failures may produce a link-only publication.
export class DestinationUnavailable extends Error {}

export default async function render(page, url) {
  await page.setViewport({ width: 1280, height: 960 })
  let response
  try {
    response = await page.goto(url, { waitUntil: 'domcontentloaded', timeout: 15000 })
  } catch (err) {
    if (err.name === 'TimeoutError' || /^net::ERR_(NAME_NOT_RESOLVED|CONNECTION_TIMED_OUT|TIMED_OUT|CONNECTION_RESET|CONNECTION_REFUSED|ADDRESS_UNREACHABLE|EMPTY_RESPONSE)\b/.test(err.message)) {
      throw new DestinationUnavailable('navigation unavailable')
    }
    throw err
  }
  if (!response?.ok()) {
    if ([401, 403, 404, 408, 410, 429, 451, 500, 502, 503, 504, 520, 521, 522, 523, 524].includes(response?.status())) {
      throw new DestinationUnavailable('navigation failed')
    }
    throw Error('invalid response')
  }
  await page.waitForFunction(() => {
    const text = document.body?.innerText.trim()
    return (text && !/^(loading|加载中|正在加载)[.。…\s]*$/i.test(text)) ||
      Array.from(document.images).some(image => image.naturalWidth >= 80 && image.offsetHeight >= 60)
  }, { timeout: 8000, polling: 200 })
  const frames = []
  const lines = new Set()
  const target = page.url()
  if (!/^https?:\/\//i.test(target)) throw Error('invalid destination')
  const login = /\/(?:sign-?in|login|log-in)(?:\/|$)/i
  if (login.test(new URL(target).pathname)) throw new DestinationUnavailable('login required')
  let top = 0
  let visible_image = false
  for (let i = 0; i < 8; i++) {
    await page.evaluate(y => window.scrollTo({ top: y, behavior: 'instant' }), top)
    await page.waitForNetworkIdle({ idleTime: i ? 650 : 1800, timeout: 6000 })
    const { text, y, bottom, height, pending, image } = await page.evaluate(() => ({
      image: Array.from(document.images).some(img => {
        const r = img.getBoundingClientRect()
        return img.naturalWidth && r.width >= 80 && r.height >= 60 && r.bottom > 0 && r.top < innerHeight && img.checkVisibility({ opacityProperty: true, visibilityProperty: true })
      }),
      text: document.body.innerText.trim(), y: scrollY, bottom: scrollY + innerHeight,
      height: document.scrollingElement.scrollHeight,
      pending: Array.from(document.images).some(img => {
        const r = img.getBoundingClientRect()
        return !img.naturalWidth && r.width > 1 && r.height > 1 && r.bottom > 0 && r.top < innerHeight &&
          r.right > 0 && r.left < innerWidth && img.checkVisibility({ opacityProperty: true, visibilityProperty: true })
      })
    }))
    if (page.url() !== target || y > top + 1 || (i && bottom <= top + 80)) throw Error('incomplete page')
    if (!i && text.length < 1200 && (/^(just a moment|请稍候)[.。…\s]*$/i.test(await page.title()) ||
        /^(?:just a moment|请稍候|verify (?:that )?you are human|请(?:完成|进行)安全验证|访问验证|请先登录|登录后(?:才能|可)(?:查看|访问)|sign in to continue)/i.test(text))) {
      throw new DestinationUnavailable('challenge')
    }
    if (pending || /^(loading|加载中|正在加载)[.。…\s]*$/i.test(text)) throw Error('incomplete page')
    visible_image ||= image
    if (!text && !visible_image) throw Error('empty page')
    if (Buffer.byteLength(text) > 96000) throw Error('page too long')
    for (const line of text.split('\n')) if (line.trim()) lines.add(line)
    frames.push(await page.screenshot({ type: 'jpeg', quality: 85, encoding: 'base64' }))
    if (bottom >= height - 1) {
      if (page.url() !== target) throw Error('navigation changed')
      return { text: [...lines].join('\n'), frames, visible_image }
    }
    top = bottom - 80
  }
  throw Error('page too long')
}
