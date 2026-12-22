import assert from 'node:assert/strict'
import { readFileSync } from 'node:fs'
import test from 'node:test'
import { github } from './ci-github.mjs'
import { inspect, recover } from './ci-retry.mjs'

const started = Date.parse('2026-12-22T10:50:45Z')
const minute = 60_000
const hour = 60 * minute
const iso = age => new Date(started + age).toISOString()
const run = {
  id: 101, path: '.github/workflows/ci.yml', event: 'push', head_branch: 'main',
  head_sha: 'abc', status: 'completed', conclusion: 'failure', run_attempt: 1,
  created_at: iso(0), updated_at: iso(15 * minute), html_url: 'https://github.com/x/y/actions/runs/101',
}
const allocationError = {
  annotation_level: 'failure',
  message: 'The job was not acquired by Runner of type hosted even after multiple attempts',
}
const lost = {
  id: 28, name: 'test (macos)', runner_id: 0, runner_name: '', steps: [], conclusion: 'cancelled',
}
const passed = { id: 30, name: 'lint', conclusion: 'success' }
const failed = { id: 31, name: 'test (linux)', conclusion: 'failure', steps: [{ name: 'Tests' }] }
const root = 'actions/runs/101'
const rerun = 'actions/jobs/28/rerun'
const bulk = root + '/rerun-failed-jobs'
const cancel = root + '/cancel'
const force = root + '/force-cancel'

function records(jobs, annotations = [allocationError]) {
  return async path => {
    const page = path.match(/\/attempts\/\d+\/jobs\?per_page=100&page=(\d+)$/)
    if (page) {
      const start = (Number(page[1]) - 1) * 100
      return { jobs: jobs.slice(start, start + 100), total_count: jobs.length }
    }
    assert.match(path, /^check-runs\/\d+\/annotations\?per_page=100$/)
    return annotations
  }
}

test('inspects each matrix member, including later pages and all runner platforms', async () => {
  const jobs = [
    ...Array(99).fill(passed), lost,
    { ...lost, name: 'test (windows 2/3)', id: 31 },
    { ...lost, name: 'docs', id: 32 }, { id: 33, conclusion: 'skipped' },
  ]
  assert.equal(await inspect(run, records(jobs)), bulk)
  assert.equal(await inspect(run, records([...jobs, failed])), 'failure')
  for (const name of ['changed paths', 'test (windows 2/3)', 'docs', 'installers (Bash 3.2)']) {
    assert.equal(await inspect(run, records([{ ...lost, name, runner_id: null }])), rerun)
  }
})

test('an allocation error cannot hide other failures or a job which started', async () => {
  for (const change of [
    { runner_id: 42 }, { runner_name: 'GitHub Actions 1' }, { steps: [{}] },
    { steps: undefined }, { conclusion: 'timed_out' }, { conclusion: 'in_progress' },
    { ...failed }, { name: 'Waiting for runner allocation', conclusion: 'failure',
      steps: [{ name: 'Require completed checks', conclusion: 'failure' }] },
  ]) {
    const jobs = [lost, { ...lost, id: 42, ...change }]
    assert.equal(await inspect(run, records(jobs)), 'failure', JSON.stringify(change))
  }
})

test('manual cancellations, capacity notices and missing annotations are not proof', async () => {
  for (const annotations of [
    [], [{ ...allocationError, message: 'The operation was canceled.' }],
    [{ annotation_level: 'notice', message: 'Due to capacity constraints...' }],
    [{ ...allocationError, annotation_level: 'notice' }],
  ]) {
    assert.equal(await inspect(run, records([lost], annotations)), 'failure')
  }
})

test('empty, all-skipped, incomplete and inconsistent job lists cannot pass', async () => {
  const success = { ...run, conclusion: 'success' }
  for (const jobs of [[], [{ conclusion: 'skipped' }], [passed, failed], [lost]]) {
    assert.equal(await inspect(success, records(jobs)), 'failure')
  }
  assert.equal(await inspect(run, records([passed])), 'failure')
  await assert.rejects(inspect(run, async () => ({ jobs: [lost], total_count: 2 })), /Incomplete/)
  await assert.rejects(inspect(run, async path => {
    if (path.includes('/annotations')) throw new Error('Checks unavailable')
    return records([lost])(path)
  }), /Checks unavailable/)
})

// Exercise the real HTTP client without the network. The check and the run
// survive controller replacement. Each new invocation has its own HTTP cache.
function scenario({ trigger = run, jobs = [lost, passed], age = 15 * minute } = {}) {
  const env = { GITHUB_API_URL: 'https://example.invalid', GITHUB_REPOSITORY: 'x/y', GH_TOKEN: 'fixture' }
  const base = env.GITHUB_API_URL + '/repos/x/y/'
  const state = {
    run: { ...trigger }, jobs, age, checks: [], calls: [], waits: [],
    get check() { return this.checks.find(c => c.external_id?.startsWith('gat-ci/101/')) },
    get commands() {
      return this.calls.filter(c => c.method === 'POST' && c.path !== 'check-runs').map(c => c.path)
    },
    complete(conclusion = 'success', jobs = [passed]) {
      Object.assign(this.run, { status: 'completed', conclusion, updated_at: iso(this.age) })
      this.jobs = jobs
    },
    async execute(action = 'completed', event = state.run, lastChance = false) {
      const api = github({ env, request, now, wait })
      return recover({ action, workflow_run: { ...event } }, { api, now, wait, lastChance })
    },
  }
  const now = () => started + state.age
  const wait = async delay => {
    state.waits.push(delay)
    state.age += delay
    assert.ok(state.age <= hour + 2 * minute, 'unbounded wait')
    state.onWait?.()
  }
  async function request(url, options) {
    assert.ok(url.startsWith(base))
    const { method, headers } = options
    const path = url.slice(base.length)
    const body = options.body && JSON.parse(options.body)
    const call = { path, method, headers, body, age: state.age }
    state.calls.push(call)
    const response = await state.before?.(call)
    if (response) return response
    if (method === 'GET') {
      if (path === root) {
        const etag = JSON.stringify([state.run.run_attempt, state.run.status])
        if (headers['If-None-Match'] === etag) return new Response(null, { status: 304 })
        return Response.json(state.run, { headers: { etag } })
      }
      if (path.startsWith('commits/abc/check-runs?')) {
        return Response.json({ total_count: state.checks.length, check_runs: state.checks })
      }
      if (path.startsWith('pulls?') || path.startsWith('git/ref/heads/')) return Response.json(state.head)
      if (path.includes('/jobs?')) assert.ok(path.startsWith(`${root}/attempts/${state.run.run_attempt}/jobs?`))
      return Response.json(await records(state.jobs)(path))
    }
    if (path === 'check-runs' && method === 'POST') {
      state.checks.push({ id: 55, app: { slug: 'github-actions' }, ...body })
      state.afterCreate?.()
      return Response.json(state.check, { status: 201 })
    }
    if (path === 'check-runs/55' && method === 'PATCH') {
      Object.assign(state.check, body)
      state.afterUpdate?.(body)
      return Response.json(state.check)
    }
    assert.equal(method, 'POST')
    if (path === rerun || path === bulk) {
      state.run.run_attempt++
      Object.assign(state.run, {
        status: 'queued', conclusion: null, run_started_at: iso(state.age),
        triggering_actor: { login: 'github-actions[bot]' },
      })
      state.afterRerun?.()
      return new Response(null, { status: 201 })
    }
    assert.ok([cancel, force].includes(path), path)
    if (state.onCancel) state.onCancel(path)
    else state.complete('cancelled', [])
    return new Response(null, { status: 202 })
  }
  return state
}

test('one ci check on the original SHA stays pending until the result is known', async () => {
  const s = scenario({ trigger: { ...run, status: 'queued', conclusion: null }, age: 0 })
  await s.execute('requested')
  assert.equal(s.check.name, 'ci')
  assert.equal(s.check.head_sha, run.head_sha)
  assert.equal(s.check.details_url, run.html_url)
  assert.equal(s.check.status, 'in_progress')
  assert.deepEqual(s.waits, [])
  s.age = 10 * minute
  s.complete('success', [passed, { conclusion: 'skipped' }])
  await s.execute()
  s.age = hour + minute
  await s.execute()
  assert.equal(s.checks.length, 1)
  assert.equal(s.check.conclusion, 'success')
  assert.deepEqual(s.commands, [])
})

test('a failed test and an unassigned results runner report a terminal ci failure', async () => {
  const s = scenario({ jobs: [failed, { ...lost, name: 'CI results' }] })
  await s.execute()
  assert.equal(s.check.name, 'ci')
  assert.equal(s.check.status, 'completed')
  assert.equal(s.check.conclusion, 'failure')
  assert.deepEqual(s.commands, [])
})

test('a cancelled workflow needs explicit allocation evidence to rerun', async () => {
  for (const assigned of [true, false]) {
    const job = assigned ? { ...lost, runner_id: 17, steps: [{ name: 'Test' }] } : lost
    const s = scenario({ trigger: { ...run, conclusion: 'cancelled' }, jobs: [job] })
    s.afterRerun = () => s.complete()
    await s.execute()
    assert.deepEqual(s.commands, assigned ? [] : [rerun])
    assert.equal(s.check.conclusion, assigned ? 'failure' : 'success')
  }
})

test('a mismatch between the live run and the webhook never authorizes a rerun', async () => {
  for (const change of [{ head_sha: 'different' }, { path: '.github/workflows/release.yml' }, { event: 'pull_request' }]) {
    const s = scenario()
    Object.assign(s.run, change)
    await assert.rejects(s.execute('completed', run, true), /identity changed/)
    assert.equal(s.check.conclusion, 'failure')
    assert.deepEqual(s.commands, [])
  }
})

test('only the affected jobs rerun, even if the old attempt is briefly visible', async () => {
  for (const jobs of [[lost, passed], [lost, { ...lost, id: 35, name: 'docs' }, passed]]) {
    const s = scenario({ jobs })
    s.before = ({ path }) => {
      if (path === root && s.run.run_attempt === 2 && s.waits.length === 1) return Response.json(run)
    }
    s.onWait = () => {
      assert.equal(s.check.status, 'in_progress')
      if (s.waits.length === 2) s.complete()
    }
    await s.execute()
    assert.deepEqual(s.commands, [jobs[1].id === 35 ? bulk : rerun])
    assert.equal(s.check.conclusion, 'success')
  }
})

test('a lost response after GitHub accepted a rerun is reconciled without a duplicate POST', async () => {
  const s = scenario()
  s.afterRerun = () => { throw new TypeError('connection reset') }
  s.onWait = () => s.complete()
  await s.execute()
  assert.deepEqual(s.commands, [rerun])
  assert.equal(s.check.conclusion, 'success')
})

test('a lost response when creating ci finds the existing check', async () => {
  const s = scenario({ jobs: [failed] })
  s.afterCreate = () => { throw new TypeError('connection reset') }
  await s.execute()
  assert.equal(s.checks.length, 1)
  assert.equal(s.check.conclusion, 'failure')
})

test('other checks with the same name cannot own this run', async () => {
  const s = scenario({ jobs: [failed] })
  const other = { id: 42, name: 'ci', external_id: 'gat-ci/100/1', app: { slug: 'github-actions' } }
  s.checks.push(other)
  await s.execute()
  assert.equal(s.check.id, 55)
  assert.equal(s.check.conclusion, 'failure')
  assert.equal(other.conclusion, undefined)
})

test('a replacement controller resumes a queued retry and processes later completion events', async () => {
  const s = scenario()
  s.afterRerun = () => s.complete('failure', [lost])
  s.onWait = () => { throw new Error('simulated replacement') }
  // Interrupt outside the HTTP client, before the next poll.
  await assert.rejects(s.execute(), /simulated replacement/)
  assert.equal(s.check.status, 'in_progress')
  assert.equal(s.run.run_attempt, 2)
  s.afterRerun = () => s.complete()
  s.onWait = undefined
  await s.execute()
  assert.deepEqual(s.commands, [rerun, rerun])
  assert.equal(s.check.conclusion, 'success')
  await s.execute('completed', run)
  assert.deepEqual(s.commands, [rerun, rerun])
})

test('a duplicate completion while GitHub is still applying the POST never sends another', async () => {
  const s = scenario()
  s.onWait = () => { throw new Error('simulated replacement') }
  await assert.rejects(s.execute(), /simulated replacement/)
  const queued = s.run
  s.run = run
  s.onWait = () => {
    s.run = queued
    s.complete()
  }
  await s.execute('completed', run)
  assert.deepEqual(s.commands, [rerun])
  assert.equal(s.check.conclusion, 'success')
})

test('an ambiguous POST that never appeared fails closed without a duplicate', async () => {
  const s = scenario()
  s.before = ({ path }) => {
    if (path === rerun) throw new TypeError('no response')
  }
  await assert.rejects(s.execute('completed', run, true), /did not confirm/)
  assert.deepEqual(s.commands, [rerun])
  assert.equal(s.check.conclusion, 'failure')
})

test('transient API lag after the completed event cannot strand the check', async () => {
  const s = scenario()
  s.complete()
  s.before = ({ path }) => {
    if (path === root && !s.waits.length) return Response.json({ ...s.run, status: 'in_progress' })
  }
  await s.execute()
  assert.equal(s.check.conclusion, 'success')
})

test('an active retry respects Retry-After and a primary rate-limit reset', async () => {
  for (const [status, headers, delay] of [
    [429, { 'Retry-After': '8' }, 8000],
    [403, { 'X-RateLimit-Remaining': '0', 'X-RateLimit-Reset': String((started + 15 * minute) / 1000 + 10) }, 8000],
  ]) {
    const s = scenario()
    s.before = ({ path }) => {
      if (path === root && s.waits.length === 1) return new Response(null, { status, headers })
    }
    s.onWait = () => { if (s.waits.length === 2) s.complete() }
    await s.execute()
    assert.deepEqual(s.commands, [rerun])
    assert.equal(s.waits[1], delay)
    assert.equal(s.check.conclusion, 'success')
  }
})

test('a transient read failure backs off, a permissions error fails closed', async () => {
  for (const status of [503, 403]) {
    const s = scenario()
    s.complete()
    s.before = ({ path }) => {
      if (path === root && !s.waits.length) return new Response(null, { status })
    }
    if (status === 503) {
      await s.execute()
      assert.deepEqual(s.waits, [1000])
      assert.equal(s.check.conclusion, 'success')
    } else {
      await assert.rejects(s.execute('completed', s.run, true), /HTTP 403/)
      assert.deepEqual(s.waits, [])
      assert.equal(s.check.conclusion, 'failure')
    }
    assert.deepEqual(s.commands, [])
  }
})

test('a real failure on a later attempt is final', async () => {
  const s = scenario()
  s.afterRerun = () => s.complete('failure', [failed])
  await s.execute()
  assert.deepEqual(s.commands, [rerun])
  assert.equal(s.check.conclusion, 'failure')
})

test('success at 60:01 fails, including a slow response to the last poll', async () => {
  const s = scenario({ age: hour - 5000 })
  s.before = ({ path }) => {
    if (path === root && s.run.run_attempt === 2) {
      s.age = hour + 1000
      s.complete()
    }
  }
  await s.execute()
  assert.deepEqual(s.commands, [rerun])
  assert.equal(s.check.conclusion, 'timed_out')
  assert.equal(s.calls.some(c => c.body?.conclusion === 'success'), false)
})

test('deadline is checked after inspecting the jobs and after publishing the result', async () => {
  for (const step of ['inspect', 'publish']) {
    const s = scenario({ age: hour - 1000 })
    s.complete()
    s.before = ({ path, body }) => {
      if (step === 'inspect' ? path.includes('/jobs?') : body?.conclusion === 'success') s.age = hour + 1000
    }
    await s.execute()
    assert.equal(s.check.conclusion, 'timed_out')
    assert.deepEqual(s.commands, [])
  }
})

test('a rate limit at the boundary cannot postpone the deadline or start another retry', async () => {
  const s = scenario({ age: hour - 5000 })
  s.before = ({ path }) => {
    if (path === root && s.run.run_attempt === 2 && s.age < hour) {
      return new Response(null, { status: 429, headers: { 'Retry-After': '60' } })
    }
  }
  await s.execute()
  assert.deepEqual(s.commands, [rerun, cancel])
  assert.equal(s.calls.find(c => c.path === cancel).age, hour)
  assert.equal(s.check.conclusion, 'timed_out')
})

test('an expired intent cannot dispatch a rerun', async () => {
  const s = scenario({ age: hour - 5000 })
  s.afterUpdate = body => { if (body.status === 'in_progress') s.age = hour }
  await s.execute()
  assert.deepEqual(s.commands, [])
  assert.equal(s.check.conclusion, 'timed_out')
})

test('the initial attempt must finish within the same 60 minutes', async () => {
  const s = scenario({ age: hour })
  s.complete()
  await s.execute()
  assert.deepEqual(s.commands, [])
  assert.equal(s.check.conclusion, 'timed_out')
})

test('rechecks time and attempt after inspection, before issuing a rerun', async () => {
  for (const change of ['time', 'attempt', 'status']) {
    const s = scenario({ age: hour - minute })
    s.before = ({ path }) => {
      if (!path.includes('/annotations')) return
      if (change === 'time') s.age = hour
      if (change === 'attempt') s.run.run_attempt++
      if (change === 'status') s.run.status = 'queued'
    }
    await s.execute()
    assert.deepEqual(s.commands, [])
  }
})

test('the original budget includes every retry, conditional reads back off and normal cancellation comes first', async () => {
  const s = scenario()
  s.onWait = () => {
    if (s.run.run_attempt === 2 && s.age >= 30 * minute) s.complete('failure', [lost])
  }
  await s.execute()
  assert.equal(s.check.conclusion, 'timed_out')
  assert.deepEqual(s.commands, [rerun, rerun, cancel])
  assert.equal(s.calls.find(c => c.path === cancel).age, hour)
  const reads = s.calls.filter(c => c.path === root)
  assert.ok(reads.some(c => c.headers['If-None-Match']))
  assert.ok(reads.length < 45, 'avoid constant 15-second polling')
})

test('only force-cancel a retry which ignores normal cancellation', async () => {
  for (const outcome of ['stuck', 'finished', 'manual']) {
    const s = scenario({ age: hour - 10_000 })
    s.onCancel = path => {
      if (path === force || outcome === 'finished') s.complete('cancelled')
      if (outcome === 'manual') s.run.run_attempt++
    }
    await s.execute()
    assert.equal(s.check.conclusion, 'timed_out')
    assert.deepEqual(s.commands, outcome === 'stuck' ? [rerun, cancel, force] : [rerun, cancel])
  }
})

test('a lost cancellation response is verified before escalation', async () => {
  const s = scenario({ age: hour - 5000 })
  s.onCancel = () => {
    s.complete('cancelled')
    throw new TypeError('connection reset')
  }
  await s.execute()
  assert.deepEqual(s.commands, [rerun, cancel])
  assert.equal(s.check.conclusion, 'timed_out')
})

test('a replacement can finish cleanup without reopening the timed-out check', async () => {
  const s = scenario({ age: hour - 10_000 })
  s.onCancel = () => {}
  await assert.rejects(s.execute(), /did not stop/)
  assert.equal(s.check.conclusion, 'timed_out')
  s.onCancel = undefined
  await s.execute('completed', run, true)
  assert.deepEqual(s.commands, [rerun, cancel, force, cancel])
  assert.equal(s.check.conclusion, 'timed_out')
})

test('a slow read starting at 60 minutes cannot delay cancellation', async () => {
  const s = scenario({ age: hour - 20_000 })
  s.before = ({ path }) => {
    if (path === root && s.age === hour) s.age += 30_000
  }
  await s.execute()
  assert.equal(s.calls.find(c => c.path === cancel).age, hour)
  assert.equal(s.check.conclusion, 'timed_out')
})

test('do not cancel an active manual rerun', async () => {
  for (const attempt of [2, 3]) {
    const s = scenario({ age: hour - 3000 })
    s.onWait = () => {
      s.run.run_attempt = attempt
      s.run.triggering_actor = { login: 'maintainer' }
    }
    await s.execute()
    assert.deepEqual(s.commands, [rerun])
  }
})

test('rejects stale PRs, deleted merge groups and unrelated workflows', async () => {
  const pr = {
    ...run, event: 'pull_request', head_branch: 'feature', pull_requests: [],
    head_repository: { id: 12, owner: { login: 'someone' } },
  }
  const open = { number: 7, head: { repo: { id: 12 }, sha: 'abc', ref: 'feature' } }
  const group = { ...run, event: 'merge_group', head_branch: 'gh-readonly-queue/main/pr-7-abc' }
  for (const [trigger, head] of [
    [pr, []],
    [pr, [{ ...open, head: { ...open.head, sha: 'newer' } }]],
    [{ ...pr, pull_requests: [{ number: 8 }] }, [open]],
    [group, null],
    [group, { object: { sha: 'newer' } }],
    [{ ...run, path: '.github/workflows/release.yml' }],
    [{ ...run, event: 'workflow_dispatch' }],
  ]) {
    const s = scenario({ trigger })
    s.head = head
    await s.execute()
    assert.deepEqual(s.commands, [])
  }
  for (const [trigger, head] of [[pr, [open]], [group, { object: { sha: 'abc' } }]]) {
    const s = scenario({ trigger })
    s.head = head
    s.afterRerun = () => s.complete()
    await s.execute()
    assert.deepEqual(s.commands, [rerun])
  }
})

test('the privileged workflow handles every completion and only checks out trusted code', () => {
  const read = name => readFileSync(new URL(`../../.github/workflows/${name}.yml`, import.meta.url), 'utf8')
  const publisher = read('ci-retry')
  assert.match(publisher, /workflows: \[CI checks\]/)
  assert.match(publisher, /types: \[requested, completed\]/)
  assert.doesNotMatch(publisher, /run_attempt|head_sha|download-artifact/)
  assert.match(publisher, /ref: \$\{\{ github\.sha \}\}/)
  assert.match(publisher, /persist-credentials: false/)
  assert.match(publisher, /checks: write/)
  assert.doesNotMatch(read('ci'), /: write|Waiting for runner allocation/)
})
