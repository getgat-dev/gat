import { readFileSync } from 'node:fs'
import { setTimeout as sleep } from 'node:timers/promises'
import { pathToFileURL } from 'node:url'
import { Deadline, github, UnknownPost } from './ci-github.mjs'

const workflow = '.github/workflows/ci.yml'
const budget = 60 * 60 * 1000
const finalPoll = 1000

async function list(api, path, key) {
  const items = []
  for (let page = 1; ; page++) {
    const data = await api(`${path}${path.includes('?') ? '&' : '?'}per_page=100&page=${page}`)
    const part = data[key]
    if (!Number.isInteger(data.total_count) || !Array.isArray(part) ||
        part.length !== Math.min(100, data.total_count - items.length)) {
      throw new Error(`Incomplete GitHub ${key} list`)
    }
    items.push(...part)
    if (items.length === data.total_count) return items
  }
}

// Inspect each matrix member, including jobs that lost their runner before
// they could report a result. A single genuine failure ends recovery.
export async function inspect(run, api) {
  const jobs = await list(api, `actions/runs/${run.id}/attempts/${run.run_attempt}/jobs`, 'jobs')
  const failed = jobs.filter(j => !['success', 'skipped'].includes(j.conclusion))
  if (!failed.length) {
    return run.conclusion === 'success' && jobs.some(j => j.conclusion === 'success') ? 'success' : 'failure'
  }
  if (!['failure', 'cancelled'].includes(run.conclusion) || failed.some(job =>
    !['cancelled', 'abandoned', 'failure'].includes(job.conclusion) ||
    ![0, null].includes(job.runner_id) || job.runner_name || job.steps?.length !== 0)) return 'failure'

  for (const job of failed) {
    const annotations = await api(`check-runs/${job.id}/annotations?per_page=100`)
    if (!annotations.some(a => a.annotation_level === 'failure' &&
        a.message.startsWith('The job was not acquired by Runner of type hosted'))) return 'failure'
  }
  return failed.length === 1 ? `actions/jobs/${failed[0].id}/rerun` : `actions/runs/${run.id}/rerun-failed-jobs`
}

// A workflow_run event can be delayed. Recheck the PR head even when
// GitHub omits pull_requests from a fork's workflow run.
async function currentHead(run, api) {
  if (run.event === 'push') return run.head_branch === 'main'
  if (run.event === 'merge_group') {
    const ref = await api(`git/ref/heads/${encodeURIComponent(run.head_branch)}`)
    return ref?.object.sha === run.head_sha
  }
  if (run.event !== 'pull_request' || !run.head_repository) return false
  const head = `${run.head_repository.owner.login}:${run.head_branch}`
  const pulls = await api(`pulls?state=open&head=${encodeURIComponent(head)}&per_page=100`)
  return pulls.some(pr => pr.head.repo?.id === run.head_repository.id &&
    pr.head.sha === run.head_sha && pr.head.ref === run.head_branch &&
    (!run.pull_requests?.length || run.pull_requests.some(p => p.number === pr.number)))
}

// workflow_run jobs belong to the default branch. The required check must
// belong to the original SHA and survive replacing the recovery runner.
async function openCheck(run, api) {
  const prefix = `gat-ci/${run.id}/`
  async function find() {
    const checks = await list(api, `commits/${run.head_sha}/check-runs?check_name=ci&filter=all`, 'check_runs')
    return checks.find(c => c.app?.slug === 'github-actions' && c.external_id?.startsWith(prefix))
  }
  let check = await find()
  if (!check) {
    try {
      check = await api('check-runs', { method: 'POST', body: {
        name: 'ci', head_sha: run.head_sha, details_url: run.html_url,
        status: 'in_progress', external_id: prefix + 1,
      } })
    } catch (error) {
      if (!(error instanceof UnknownPost)) throw error
      check = await find()
      if (!check) throw error
    }
  }
  const attempt = Number(check.external_id.slice(prefix.length))
  if (!Number.isSafeInteger(attempt) || attempt < 1) throw new Error('Invalid CI check attempt')
  return {
    attempt,
    conclusion: check.conclusion,
    update: (next, fields, until) => api(`check-runs/${check.id}`, {
      method: 'PATCH', body: { external_id: prefix + next, ...fields }, until,
    }),
  }
}

function ownedRetry(run, attempt) {
  return attempt > 1 && run.run_attempt === attempt && run.triggering_actor?.login === 'github-actions[bot]'
}

// A rerun request can take time to appear, and the REST API can lag
// behind the completion webhook. Don't dispatch against the old state.
function awaitingAttempt(run, expected, completed) {
  return run.run_attempt < expected || run.run_attempt < completed ||
    (run.run_attempt === completed && run.status !== 'completed')
}

async function stopRetry(path, attempt, api, wait, confirmed) {
  const active = async () => {
    const run = await api(path)
    return ownedRetry(run, attempt) && run.status !== 'completed'
  }
  if (!confirmed && !await active()) return
  for (const action of ['cancel', 'force-cancel']) {
    try {
      await api(`${path}/${action}`, { method: 'POST' })
    } catch (error) {
      if (!(error instanceof UnknownPost) && await active()) throw error
    }
    // A 202 only acknowledges the request. Escalate only if the same
    // attempt still hasn't stopped after normal cancellation.
    for (const delay of [2000, 4000, 8000]) {
      await wait(delay)
      if (!await active()) return
    }
  }
  throw new Error('GitHub did not stop the retry')
}

export async function recover({ action, workflow_run: trigger }, {
  api = github(), now = Date.now, wait = sleep, lastChance = false,
} = {}) {
  if (trigger.path !== workflow || !['requested', 'completed'].includes(action) ||
      !['pull_request', 'merge_group', 'push'].includes(trigger.event)) return

  const end = Date.parse(trigger.created_at) + budget
  if (!Number.isFinite(end)) throw new Error('Missing CI creation time')
  const path = `actions/runs/${trigger.id}`
  const withinBudget = (url, options) => api(url, { ...options, until: end })
  const check = await openCheck(trigger, api)
  let expected = check.attempt
  let confirmed = false
  // Redelivery after the deadline must never overwrite a timely result.
  if (check.conclusion && trigger.run_attempt <= expected) {
    if (check.conclusion === 'timed_out' && expected > 1 && lastChance) {
      await stopRetry(path, expected, api, wait, false)
    }
    return
  }
  const completed = action === 'completed' ? trigger.run_attempt : 0
  const finish = (conclusion, summary, attempt = expected) => check.update(attempt, {
    status: 'completed', conclusion, output: { title: `CI ${conclusion}`, summary },
  }, conclusion === 'success' ? end : undefined)

  try {
    let delay = 2000
    let awaitingSince = now()
    for (;;) {
      if (now() >= end) throw new Deadline()
      const run = await withinBudget(path, { conditional: true })
      if (run.path !== workflow || run.head_sha !== trigger.head_sha || run.event !== trigger.event) {
        throw new Error('CI run identity changed')
      }
      if (now() >= end) throw new Deadline()
      if (awaitingAttempt(run, expected, completed)) {
        if (now() - awaitingSince >= 60_000) throw new Error('GitHub did not confirm the expected CI attempt')
      } else if (run.status === 'completed') {
        const result = await inspect(run, withinBudget)
        if (now() >= end || Date.parse(run.updated_at) >= end) throw new Deadline()
        if (result === 'success') {
          await finish('success', 'All CI jobs passed or were skipped.', run.run_attempt)
          if (now() >= end) throw new Deadline()
          return
        }
        if (result === 'failure' || (run.run_attempt > 1 && !ownedRetry(run, expected))) {
          return await finish('failure', 'CI did not pass. See the workflow run for details.', run.run_attempt)
        }
        if (!await currentHead(run, withinBudget)) {
          return await finish('cancelled', 'The original pull request or merge group is no longer current.')
        }

        // Record ownership before the non-idempotent POST. A duplicate
        // completion can observe the claim without dispatching twice.
        if (now() >= end) throw new Deadline()
        await check.update(expected + 1, {
          status: 'in_progress',
          output: { title: 'Waiting for runner allocation', summary: `Retrying CI in attempt ${expected + 1}.` },
        }, end)
        const latest = await withinBudget(path)
        if (latest.run_attempt !== expected || latest.status !== 'completed' ||
            latest.conclusion !== run.conclusion) return
        if (now() >= end) throw new Deadline()
        expected++
        awaitingSince = now()
        try {
          await withinBudget(result, { method: 'POST' })
        } catch (error) {
          if (!(error instanceof UnknownPost)) throw error
          console.warn('Rerun response lost. Checking the attempt before proceeding.')
        }
        delay = 2000
      } else if (!ownedRetry(run, expected)) {
        // The normal path is entirely event driven. Only monitor an active
        // automatic retry, never a maintainer's manual rerun.
        return
      } else if (end - now() <= finalPoll) {
        // Confirm ownership just before expiry. Starting another GET at
        // the cutoff would add its latency to the cancellation request.
        confirmed = true
      }

      // A completion normally replaces this controller. Conditional reads
      // also cover delayed events and events suppressed by GITHUB_TOKEN.
      const remaining = end - now()
      const wake = remaining > finalPoll ? remaining - finalPoll : remaining
      await wait(Math.max(0, Math.min(delay, wake)))
      delay = Math.min(delay * 2, 120_000)
    }
  } catch (error) {
    if (error instanceof Deadline || now() >= end) {
      await Promise.all([
        finish('timed_out', 'CI exceeded 60 minutes from the original run creation time.'),
        expected > 1 && stopRetry(path, expected, api, wait, confirmed),
      ])
      return
    }
    // Let the replacement job resume without failing the merge queue first.
    if (lastChance) await finish('failure', 'Could not verify CI. See the CI result workflow for details.')
    throw error
  }
}

if (process.argv[1] && import.meta.url === pathToFileURL(process.argv[1]).href) {
  await recover(JSON.parse(readFileSync(process.env.GITHUB_EVENT_PATH, 'utf8')), {
    lastChance: process.env.GITHUB_JOB === 'resume',
  })
}
