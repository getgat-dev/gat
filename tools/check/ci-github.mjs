import { setTimeout as sleep } from 'node:timers/promises'

export class Deadline extends Error {
  constructor() {
    super('CI exceeded its original 60-minute deadline')
  }
}

// GitHub may have applied a write before the connection failed. Callers must
// reconcile a POST against the run or check instead of blindly resending it.
export class UnknownPost extends Error {}

function throttle(response, now) {
  if (![403, 429].includes(response?.status)) return
  const headers = response.headers
  if (headers.has('retry-after')) return Number(headers.get('retry-after')) * 1000
  if (headers.get('x-ratelimit-remaining') === '0' && headers.has('x-ratelimit-reset')) {
    return Math.max(1000, Number(headers.get('x-ratelimit-reset')) * 1000 - now)
  }
  if (response.status === 429) return 60_000
}

export function github({ env = process.env, request = fetch, now = Date.now, wait = sleep } = {}) {
  const { GITHUB_API_URL, GITHUB_REPOSITORY, GH_TOKEN } = env
  const headers = {
    Accept: 'application/vnd.github+json',
    Authorization: `Bearer ${GH_TOKEN}`,
    'X-GitHub-Api-Version': '2026-03-10',
  }
  // Only the run being monitored needs conditional requests.
  let cached
  return async (path, { method = 'GET', body, until = Infinity, conditional = false } = {}) => {
    for (let attempt = 0; ; attempt++) {
      const remaining = until - now()
      if (remaining <= 0) throw new Deadline()
      const etag = conditional && cached?.path === path && cached.etag
      let response
      try {
        response = await request(`${GITHUB_API_URL}/repos/${GITHUB_REPOSITORY}/${path}`, {
          method,
          headers: {
            ...headers,
            ...(body && { 'Content-Type': 'application/json' }),
            ...(etag && { 'If-None-Match': etag }),
          },
          body: body && JSON.stringify(body),
          redirect: 'error',
          signal: AbortSignal.timeout(Math.min(10_000, remaining)),
        })
        if (response.status === 304 && etag) return cached.value
        if (response.status === 404 && path.startsWith('git/ref/heads/')) return null
        if (!response.ok) throw new Error(`GitHub returned HTTP ${response.status} for ${method} ${path}`)
        if (method === 'POST' && !body) return
        const value = await response.json()
        if (conditional) cached = { path, etag: response.headers.get('etag'), value }
        return value
      } catch (error) {
        const delay = throttle(response, now())
        if (delay === undefined) {
          if (response && !response.ok && response.status < 500) throw error
          if (method === 'POST') throw new UnknownPost(error.message, { cause: error })
        }
        if (attempt >= 3 || !Number.isFinite(delay ?? 0)) throw error
        const backoff = delay ?? 1000 * 2 ** attempt
        if (now() + backoff >= until) {
          await wait(Math.max(0, until - now()))
          throw new Deadline()
        }
        await wait(backoff)
      }
    }
  }
}
