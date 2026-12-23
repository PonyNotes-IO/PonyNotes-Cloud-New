import { timingSafeEqual } from 'node:crypto'
import { createServer } from 'node:http'
import { isIP } from 'node:net'
import puppeteer from 'puppeteer-core'
import render, { DestinationUnavailable } from './render.mjs'

const token = process.env.PONYNOTES_PUBLISH_BROWSER_TOKEN?.trim()
if (!token) throw Error('Missing browser service token')
delete process.env.PONYNOTES_PUBLISH_BROWSER_TOKEN
const authorization = Buffer.from(`Bearer ${token}`)

function launch(signal) {
  return puppeteer.launch({
    executablePath: '/usr/bin/chromium', pipe: true, signal, timeout: 10000,
    env: { HOME: '/tmp', PATH: process.env.PATH, LANG: 'C.UTF-8' },
    args: ['--disable-quic', '--disable-extensions', '--lang=zh-CN'],
  })
}

async function readTarget(req) {
  const chunks = []
  let size = 0
  for await (const chunk of req) {
    size += chunk.length
    if (size > 8192) throw Error('request too large')
    chunks.push(chunk)
  }
  const body = JSON.parse(Buffer.concat(chunks).toString('utf8'))
  if (typeof body?.url !== 'string' || Object.keys(body).length !== 1) throw Error('expected URL')
  const url = new URL(body.url)
  if (!['http:', 'https:'].includes(url.protocol) || url.username || url.password || url.port ||
      !url.hostname.includes('.') || isIP(url.hostname) || url.hostname.startsWith('[') ||
      /\.(local|localhost|internal)\.?$/i.test(url.hostname)) throw Error('invalid URL')
  return url.href
}

// One fresh browser per job. Never reuse cookies, storage or service workers.
let busy = false
const server = createServer({ requestTimeout: 10000, headersTimeout: 5000 }, async (req, res) => {
  const finish = status => res.writeHead(status).end()
  if (req.method === 'GET' && req.url === '/health') return finish(204)
  if (req.method !== 'POST' || req.url !== '/render') return finish(404)
  const supplied = Buffer.from(req.headers.authorization || '')
  if (supplied.length !== authorization.length || !timingSafeEqual(supplied, authorization)) return finish(403)
  let url
  try { url = await readTarget(req) } catch { return finish(400) }
  if (busy) return finish(503)
  busy = true
  const controller = new AbortController()
  const timer = setTimeout(() => controller.abort(), 50000)
  res.once('close', () => controller.abort())
  let browser, body, failure = 502
  try {
    browser = await launch(controller.signal)
    const page = await browser.newPage()
    body = JSON.stringify(await render(page, url))
  } catch (err) {
    // Never log the visitor's URL or page content.
    if (err instanceof DestinationUnavailable && !controller.signal.aborted) failure = 424
  } finally {
    if (browser) await browser.close().catch(() => browser.process()?.kill('SIGKILL'))
    clearTimeout(timer)
    busy = false
  }
  if (res.destroyed) return
  if (!body) return finish(failure)
  if (Buffer.byteLength(body) > 10 * 1024 * 1024) return finish(413)
  res.writeHead(200, { 'Content-Type': 'application/json', 'Cache-Control': 'no-store' }).end(body)
})

// Do not advertise readiness if the kernel cannot run Chromium's sandbox.
const probe = await launch()
await probe.close()
server.listen(8080, '0.0.0.0')
