import assert from 'node:assert/strict'
import { createServer } from 'node:http'
import { test } from 'node:test'
import puppeteer from 'puppeteer-core'
import render, { DestinationUnavailable } from './render.mjs'

test('captures delayed and lazy content, refuses empty and failed pages', async t => {
  const site = createServer((req, res) => {
    res.setHeader('Content-Type', 'text/html; charset=utf-8')
    if (req.url === '/error') res.statusCode = 404
    if (req.url === '/challenge') return res.end('<title>Just a moment...</title><body>Verify you are human</body>')
    if (req.url === '/captcha') return res.end('<body>请完成安全验证</body>')
    if (req.url === '/denied') return res.writeHead(403).end()
    if (req.url === '/article') return res.writeHead(302, { Location: '/signin' }).end()
    if (req.url === '/signin') return res.end('<body>登录</body>')
    if (req.url === '/long') return res.end(`<body style="font-size:9px">${'中'.repeat(12000)}末尾<img width="1" height="1"></body>`)
    res.end(req.url === '/dynamic' ? `<!doctype html><body><script>
      setTimeout(() => {
        document.body.innerHTML = '<div style="height:1200px">动态正文</div><p></p>'
        window.onscroll = () => document.querySelector('p').textContent = '滚动后加载'
      }, 150)
    </script>` : '<!doctype html><body></body>')
  })
  await new Promise(resolve => site.listen(0, '127.0.0.1', resolve))
  t.after(() => site.close())
  const browser = await puppeteer.launch({ executablePath: process.env.CHROME_BIN || '/usr/bin/chromium', pipe: true })
  t.after(() => browser.close())
  const page = await browser.newPage()
  const visit = path => render(page, `http://127.0.0.1:${site.address().port}/${path}`)
  const result = await visit('dynamic')
  assert.match(result.text, /动态正文[\s\S]*滚动后加载/)
  assert.notEqual(result.frames[0], result.frames.at(-1))
  for (const frame of result.frames) assert.equal(Buffer.from(frame, 'base64').readUInt16BE(), 0xffd8)
  assert.match((await visit('long')).text, /末尾/)
  for (const path of ['article', 'error', 'challenge', 'captcha', 'denied']) {
    await assert.rejects(visit(path), DestinationUnavailable)
  }
  for (const message of ['net::ERR_NAME_NOT_RESOLVED', 'net::ERR_CONNECTION_TIMED_OUT', 'net::ERR_TIMED_OUT',
    'net::ERR_CONNECTION_REFUSED', 'net::ERR_ADDRESS_UNREACHABLE']) {
    await assert.rejects(render({ setViewport() {}, goto() { throw Error(message) } }, 'https://example.org'), DestinationUnavailable)
  }
  for (const message of ['Target closed', 'net::ERR_BLOCKED_BY_CLIENT', 'net::ERR_CERT_INVALID']) {
    const failure = Error(message)
    await assert.rejects(render({ setViewport() {}, goto() { throw failure } }, 'https://example.org'), e => e === failure)
  }
  await assert.rejects(visit('blank'), { name: 'TimeoutError' })
})
