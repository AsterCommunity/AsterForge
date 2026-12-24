// Release identity and exact-SHA CI gates shared by preparation and publication.
const branch = 'automation/forge-release';
const required = ['Rust CI', 'Forge Release Checks'];

function trustedReleasePr(pr, repo, sha) {
  return pr.merged_at != null && pr.merge_commit_sha === sha &&
    pr.base.ref === 'master' && pr.head.ref === branch &&
    pr.head.repo?.full_name === `${repo.owner}/${repo.repo}` &&
    pr.base.repo?.full_name === `${repo.owner}/${repo.repo}`;
}
function checksPassed(runs, sha) {
  return required.every(name => {
    const latest = runs.filter(run => run.name === name && run.head_sha === sha &&
      run.event === 'push' && run.head_branch === 'master').sort((a, b) => b.id - a.id)[0];
    return latest?.conclusion === 'success';
  });
}
async function releasePr(github, repo, sha) {
  const prs = await github.paginate(github.rest.repos.listPullRequestsAssociatedWithCommit, {...repo, commit_sha: sha, per_page: 100});
  for (const pr of prs) {
    if (!trustedReleasePr(pr, repo, sha)) continue;
    const files = await github.paginate(github.rest.pulls.listFiles, {...repo, pull_number: pr.number, per_page: 100});
    if (files.some(file => file.filename === 'release-plan.json' && file.status !== 'removed')) return pr;
  }
  return null;
}
async function pendingRelease({github, context, master, request = fetch}) {
  const repo = context.repo;
  const run = context.payload.workflow_run;
  const sha = run.head_sha;
  if (run.event !== 'push' || run.head_branch !== 'master' ||
      run.head_repository?.full_name !== `${repo.owner}/${repo.repo}` ||
      !required.includes(run.name) || !/^[0-9a-f]{40}$/.test(sha)) return '';
  const path = 'release-plan.json';
  const {data: changes} = await github.rest.repos.listCommits({...repo, sha: master, path, per_page: 1});
  if (changes[0]?.sha !== sha || !await releasePr(github, repo, sha)) return '';
  const {data} = await github.rest.repos.getContent({...repo, ref: sha, path});
  const manifest = JSON.parse(Buffer.from(data.content, 'base64').toString('utf8'));
  if (manifest.format_version !== 2 || !/^[0-9a-f]{40}$/.test(manifest.base_commit)) return '';
  for (const {name, version} of releaseTags(manifest)) {
    const response = await request(`https://crates.io/api/v1/crates/${name}/${encodeURIComponent(version)}`, {
      headers: {'User-Agent': 'AsterForge CI (https://github.com/AsterCommunity/AsterForge)'},
      signal: AbortSignal.timeout(10000), redirect: 'error',
    });
    await response.body?.cancel();
    if (response.status === 404) return sha;
    if (response.status !== 200) throw new Error(`Registry lookup for ${name} returned ${response.status}`);
  }
  return '';
}

async function gate({github, context, core}) {
  const repo = context.repo;
  const completion = context.eventName === 'workflow_run';
  if (!completion && context.eventName !== 'workflow_dispatch') throw new Error('Unsupported release event');
  const run = completion ? context.payload.workflow_run : null;
  if (completion && !run) throw new Error('Missing completed workflow payload');
  const sha = run?.head_sha ?? process.env.RELEASE_REVISION;
  if (!/^[0-9a-f]{40}$/.test(sha ?? '')) throw new Error('Release retry requires a full commit SHA');
  if (run && (run.head_branch !== 'master' || run.head_repository?.full_name !== `${repo.owner}/${repo.repo}`)) return;
  const pr = await releasePr(github, repo, sha);
  if (!pr) { core.info('Commit is not a merged release PR; no publication.'); return; }
  const {data} = await github.rest.actions.listWorkflowRunsForRepo({...repo, head_sha: sha, per_page: 100});
  if (!checksPassed(data.workflow_runs, sha)) { core.info('Waiting for both exact-commit CI workflows.'); return; }
  // crates.io rejects workflow_run OIDC identities. Dispatch the reviewed SHA
  // instead; the new run repeats these gates before requesting credentials.
  if (completion) {
    await github.rest.actions.createWorkflowDispatch({
      ...repo, workflow_id: 'forge-release.yml', ref: 'master', inputs: {revision: sha},
    });
    core.info(`Dispatched publication of reviewed release ${sha}.`);
    return;
  }
  core.setOutput('sha', sha);
}
// Release tags are `<crate>/<version>` (for example `aster_forge_db/0.1.0-beta.1`): the
// machine-checkable "released" signal of RFC 0001 revision 4, created once the batch publishes.
const CRATE_NAME = /^[A-Za-z0-9][A-Za-z0-9_-]*$/;
const VERSION = /^[0-9A-Za-z.+-]+$/;

function releaseTags(plan) {
  if (!plan || plan.format_version !== 2 || !plan.plan || !Array.isArray(plan.plan.publish_order)) {
    throw new Error('Invalid release plan: expected format_version 2 with publish_order');
  }
  if (plan.plan.publish_order.length === 0) throw new Error('Release plan has no crates to tag');
  const tags = [];
  const seen = new Set();
  for (const crate of plan.plan.publish_order) {
    if (!crate || typeof crate.name !== 'string' || !CRATE_NAME.test(crate.name) ||
        typeof crate.version !== 'string' || !VERSION.test(crate.version)) {
      throw new Error(`Invalid release plan entry: ${JSON.stringify(crate)}`);
    }
    const tag = `${crate.name}/${crate.version}`;
    if (seen.has(tag)) throw new Error(`Duplicate release tag ${tag}`);
    seen.add(tag);
    tags.push({name: crate.name, version: crate.version, tag});
  }
  return tags;
}

async function tagRelease({github, context, core, sha, plan}) {
  const repo = context.repo;
  if (!/^[0-9a-f]{40}$/.test(sha ?? '')) throw new Error('Tagging requires a full commit SHA');
  for (const {tag} of releaseTags(plan)) {
    const ref = `tags/${tag}`;
    let existing = null;
    try {
      const {data} = await github.rest.git.getRef({...repo, ref});
      existing = data.object;
    } catch (error) {
      if (error.status !== 404) throw error;
    }
    if (existing) {
      if (existing.sha !== sha) {
        throw new Error(`Tag ${tag} already points at ${existing.sha}, not release ${sha}`);
      }
      core.info(`Tag ${tag} already points at ${sha}.`);
      continue;
    }
    try {
      await github.rest.git.createRef({...repo, ref: `refs/${ref}`, sha});
      core.info(`Tagged ${tag} at ${sha}.`);
    } catch (error) {
      if (error.status !== 422) throw error;
      // A concurrent run may have created it after the lookup; accept only the same commit.
      const {data} = await github.rest.git.getRef({...repo, ref});
      if (data.object.sha !== sha) {
        throw new Error(`Tag ${tag} already points at ${data.object.sha}, not release ${sha}`);
      }
    }
  }
}

module.exports = {branch, trustedReleasePr, checksPassed, releasePr, pendingRelease, gate, releaseTags, tagRelease};
