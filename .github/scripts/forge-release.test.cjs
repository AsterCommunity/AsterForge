const {test} = require('node:test');
const assert = require('node:assert/strict');
const {readFileSync} = require('node:fs');
const {join} = require('node:path');
const {trustedReleasePr,checksPassed,releasePr,pendingRelease,gate} = require('./forge-release.cjs');

const workflow = name => readFileSync(join(__dirname, '..', 'workflows', name), 'utf8');

// Check the release workflow's single-line `uses:` fields, including named steps.
// Reviewers verify the tag against upstream; release checks must work offline.
// AsterCommunity/aster-automation is the organization's own action: it is
// pinned to its moving vX.Y tag, which the action's tag ruleset only moves
// forward within the minor line.
const AUTOMATION_TAG = /^AsterCommunity\/aster-automation@v\d+\.\d+$/;
function invalidReleasePins(source) {
  const fields = source.matchAll(/^[ \t]*(?:-[ \t]+)?uses[ \t]*:(.*)$/gm);
  const remote = Array.from(fields, match => match[1].trim()).filter(action => !action.startsWith('./'));
  assert.ok(remote.length, 'no remote uses: fields found in the release workflow');
  return remote.filter(action => !AUTOMATION_TAG.test(action) && !/^[^@\s]+@[0-9a-f]{40}\s+# (?:v\d+(?:\.\d+)*|post-v\d+(?:\.\d+)*)$/.test(action));
}

test('every remote action in the publication workflow pins a full commit and names its upstream tag', () => {
  assert.deepEqual(invalidReleasePins(workflow('forge-release.yml')), []);
});

test('release pins exclude local steps but reject floating refs, malformed SHAs and missing tags', () => {
  const commit = 'a'.repeat(40);
  const invalid = ['v1', 'stable', commit.slice(1), commit + '0', commit.slice(1) + 'z']
    .map(ref => `org/action@${ref} # v1`);
  invalid.push(`org/action@${commit}`);
  invalid.push('AsterCommunity/aster-automation@v0.1.12', 'AsterCommunity/aster-automation@main');
  const steps = [
    '- uses: ./.github/actions/sync-forge-dependencies',
    '# - uses: org/action@unused',
    `- uses: org/action@${commit} # v1.2.3`,
    `- uses: org/action@${commit} # post-v1.2.3`,
    '- uses: AsterCommunity/aster-automation@v0.1',
    ...invalid.map(action => `- name: Named step\n  uses: ${action}`),
    '- uses: org/action@main',
  ];
  assert.deepEqual(invalidReleasePins(steps.join('\n')), [...invalid, 'org/action@main']);
  assert.throws(() => invalidReleasePins('steps: []'), /no remote uses:/);
});

test('publish explicitly installs the Rust version used to test the release tool', () => {
  function toolchain(file, job) {
    const block = workflow(file).split(/^  (?=[\w-]+:)/m).find(part => part.startsWith(`${job}:`));
    const install = block?.match(/^ +(?:- )?uses: dtolnay\/rust-toolchain@.*\r?\n +with:\r?\n +toolchain: (\d+\.\d+\.\d+)$/m);
    assert.ok(install, `${file}: ${job} must select a concrete Rust version`);
    return install[1];
  }
  assert.equal(toolchain('forge-release.yml', 'publish'), toolchain('forge-release-checks.yml', 'tool'));
});

const repo={owner:'org',repo:'forge'},sha='a'.repeat(40);
const good={number:1,merged_at:'2026-11-17',merge_commit_sha:sha,base:{ref:'master',repo:{full_name:'org/forge'}},head:{ref:'automation/forge-release',repo:{full_name:'org/forge'}}};
test('only the merged same-repo release branch at this SHA authorizes publishing',()=>{
  assert.equal(trustedReleasePr(good,repo,sha),true);
  for(const pr of [{...good,merged_at:null},{...good,merge_commit_sha:'b'.repeat(40)},{...good,head:{...good.head,ref:'feature'}},{...good,head:{...good.head,repo:{full_name:'attacker/fork'}}},{...good,base:{...good.base,ref:'develop'}}]) assert.equal(trustedReleasePr(pr,repo,sha),false);
});
const run=(name,id,conclusion='success')=>({name,id,conclusion,head_sha:sha,event:'push',head_branch:'master'});
test('both exact-SHA latest CI runs must succeed',()=>{
  const runs=[run('Rust CI',1),run('Forge Release Checks',2)];assert.equal(checksPassed(runs,sha),true);
  assert.equal(checksPassed(runs,'b'.repeat(40)),false);
  assert.equal(checksPassed(runs.slice(0,1),sha),false);
  assert.equal(checksPassed([...runs,run('Rust CI',3,'failure')],sha),false);
  assert.equal(checksPassed([...runs,run('Rust CI',3,null)],sha),false);
  assert.equal(checksPassed(runs.map(r=>({...r,event:'pull_request'})),sha),false);
});
test('release PR must actually change the plan and not remove it',async()=>{
  for(const [files,expected] of [[[],false],[[{filename:'release-plan.json',status:'removed'}],false],[[{filename:'release-plan.json',status:'modified'}],true]]) {
    const associated=()=>{},listFiles=()=>{};
    const github={rest:{repos:{listPullRequestsAssociatedWithCommit:associated},pulls:{listFiles}},paginate:async fn=>fn===associated?[good]:files};
    assert.equal(Boolean(await releasePr(github,repo,sha)),expected);
  }
});

// Exercise the complete gate with fake GitHub endpoints; no production workflow
// is dispatched and no publication credentials are requested by these tests.
function gateHarness({eventName='workflow_run', pr=good, files=[{filename:'release-plan.json',status:'modified'}], runs=[run('Rust CI',1),run('Forge Release Checks',2)], source={}}={}) {
  const associated=()=>{},listFiles=()=>{};
  const dispatches=[],outputs={};
  const github={
    rest:{
      repos:{listPullRequestsAssociatedWithCommit:associated},
      pulls:{listFiles},
      actions:{
        listWorkflowRunsForRepo:async()=>({data:{workflow_runs:runs}}),
        createWorkflowDispatch:async request=>{dispatches.push(request);},
      },
    },
    paginate:async endpoint=>endpoint===associated?(pr?[pr]:[]):files,
  };
  const context={repo,eventName,payload:{}};
  if(eventName==='workflow_run') context.payload.workflow_run={head_sha:sha,head_branch:'master',head_repository:{full_name:'org/forge'},...source};
  const core={info:()=>{},setOutput:(key,value)=>{outputs[key]=value;}};
  return {github,context,core,dispatches,outputs};
}

test('successful CI dispatches the fixed release SHA without authorizing a workflow_run upload',async()=>{
  const harness=gateHarness();
  await gate(harness);
  assert.deepEqual(harness.dispatches,[{...repo,workflow_id:'forge-release.yml',ref:'master',inputs:{revision:sha}}]);
  assert.deepEqual(harness.outputs,{});
});

test('workflow_dispatch repeats review and CI gates, then authorizes only the original SHA',async t=>{
  const previous=process.env.RELEASE_REVISION;
  t.after(()=>{if(previous===undefined) delete process.env.RELEASE_REVISION; else process.env.RELEASE_REVISION=previous;});
  process.env.RELEASE_REVISION=sha;
  const harness=gateHarness({eventName:'workflow_dispatch'});
  await gate(harness);
  assert.deepEqual(harness.outputs,{sha});
  assert.deepEqual(harness.dispatches,[]);
  for(const overrides of [{pr:null},{pr:{...good,merged_at:null}},{files:[]},{runs:[run('Rust CI',1)]},{runs:[run('Rust CI',1),run('Forge Release Checks',2,'failure')]}]) {
    const rejected=gateHarness({eventName:'workflow_dispatch',...overrides});
    await gate(rejected);
    assert.deepEqual(rejected.outputs,{});
    assert.deepEqual(rejected.dispatches,[]);
  }
});

test('untrusted sources, missing plans and unsuccessful latest checks cannot dispatch',async()=>{
  for(const overrides of [
    {source:{head_branch:'feature'}},
    {source:{head_repository:{full_name:'attacker/fork'}}},
    {pr:{...good,head:{...good.head,ref:'feature'}}},
    {pr:{...good,merge_commit_sha:'b'.repeat(40)}},
    {pr:{...good,merged_at:null}},
    {files:[{filename:'release-plan.json',status:'removed'}]},
    {runs:[run('Rust CI',1)]},
    {runs:[run('Rust CI',1),run('Forge Release Checks',2),run('Rust CI',3,null)]},
  ]) {
    const harness=gateHarness(overrides);
    await gate(harness);
    assert.deepEqual(harness.dispatches,[]);
    assert.deepEqual(harness.outputs,{});
  }
});

test('unsupported events, missing completion payloads and abbreviated SHAs fail closed',async()=>{
  await assert.rejects(gate(gateHarness({eventName:'push'})),/Unsupported release event/);
  const missing=gateHarness();
  delete missing.context.payload.workflow_run;
  await assert.rejects(gate(missing),/Missing completed workflow payload/);
  for(const head_sha of ['abc123','master','', 'a'.repeat(39),'a'.repeat(41)]) {
    const harness=gateHarness({source:{head_sha}});
    await assert.rejects(gate(harness),/full commit SHA/);
    assert.deepEqual(harness.dispatches,[]);
    assert.deepEqual(harness.outputs,{});
  }
});

test('dispatch errors stop the gate without falling back to a workflow_run upload',async()=>{
  const harness=gateHarness();
  harness.github.rest.actions.createWorkflowDispatch=async()=>{throw new Error('GitHub unavailable');};
  await assert.rejects(gate(harness),/GitHub unavailable/);
  assert.deepEqual(harness.outputs,{});
});

const {releaseTags, tagRelease} = require('./forge-release.cjs');

function planOf(order) {
  return {format_version: 2, base_commit: 'a'.repeat(40), plan: {changed: order, runtime_or_build_impact: order, dev_only_impact: [], publish_order: order}};
}

function pendingHarness({latest = sha, statuses = [200, 404], source, plan, ...options} = {}) {
  const harness = gateHarness({...options, source: {event: 'push', name: 'Rust CI', ...source}});
  harness.master = 'c'.repeat(40);
  const manifest = plan ?? planOf([{name: 'first', version: '1.0.0'}, {name: 'second', version: '2.0.0'}]);
  harness.github.rest.repos.listCommits = async query => {
    assert.deepEqual(query, {...repo, sha: harness.master, path: 'release-plan.json', per_page: 1});
    return {data: [{sha: latest}]};
  };
  harness.github.rest.repos.getContent = async query => {
    assert.deepEqual(query, {...repo, ref: sha, path: 'release-plan.json'});
    return {data: {content: Buffer.from(JSON.stringify(manifest)).toString('base64')}};
  };
  harness.urls = [];
  harness.request = async url => {
    harness.urls.push(url);
    return {status: statuses.shift()};
  };
  return harness;
}

test('only the current reviewed plan with unpublished versions qualifies for older push retries', async () => {
  for (const name of ['Rust CI', 'Forge Release Checks']) {
    const harness = pendingHarness({source: {name}});
    assert.equal(await pendingRelease(harness), sha);
    assert.deepEqual(harness.urls, ['https://crates.io/api/v1/crates/first/1.0.0', 'https://crates.io/api/v1/crates/second/2.0.0']);
    assert.deepEqual(harness.dispatches, []);
  }
  assert.equal(await pendingRelease(pendingHarness({statuses: [200, 200]})), '');
  await assert.rejects(pendingRelease(pendingHarness({statuses: [503]})), /Registry lookup.*503/);
});

test('untrusted, superseded or unanchored releases cannot request a retry', async () => {
  for (const options of [
    {source: {event: 'pull_request'}}, {source: {name: 'Rust Full Validation'}},
    {source: {head_repository: {full_name: 'fork/forge'}}}, {source: {head_branch: 'other'}},
    {latest: 'b'.repeat(40)}, {pr: null}, {pr: {...good, merged_at: null}},
    {pr: {...good, merge_commit_sha: 'b'.repeat(40)}}, {files: []},
    {files: [{filename: 'release-plan.json', status: 'removed'}]},
    {plan: {format_version: 1}}, {plan: {format_version: 2, base_commit: 'short'}},
  ]) {
    const harness = pendingHarness(options);
    assert.equal(await pendingRelease(harness), '');
    assert.deepEqual(harness.urls, []);
    assert.deepEqual(harness.dispatches, []);
  }
});

test('release tags follow crate_name/version in publish order', () => {
  const plan = planOf([{name: 'aster_forge_db', version: '0.1.0-beta.1'}, {name: 'aster_forge_audit', version: '0.1.0-beta.1'}]);
  assert.deepEqual(releaseTags(plan).map(({tag}) => tag), ['aster_forge_db/0.1.0-beta.1', 'aster_forge_audit/0.1.0-beta.1']);
});

test('invalid or empty release plans cannot produce tags', () => {
  for (const plan of [
    null,
    {},
    {format_version: 1, plan: {publish_order: [{name: 'a', version: '1.0.0'}]}},
    planOf([]),
    planOf([{name: 'Bad Name', version: '1.0.0'}]),
    planOf([{name: 'ok', version: 'not a version'}]),
    planOf([{name: 'ok', version: '1.0.0'}, {name: 'ok', version: '1.0.0'}]),
  ]) {
    assert.throws(() => releaseTags(plan));
  }
});

function tagHarness({refs = {}, createError = null} = {}) {
  const created = [];
  const existing = new Map(Object.entries(refs));
  const github = {rest: {git: {
    getRef: async ({ref}) => {
      if (!existing.has(ref)) { const error = new Error('Not Found'); error.status = 404; throw error; }
      return {data: {object: {sha: existing.get(ref)}}};
    },
    createRef: async ({ref, sha}) => {
      if (createError) throw createError;
      const key = ref.replace(/^refs\//, '');
      if (existing.has(key)) { const error = new Error('Reference already exists'); error.status = 422; throw error; }
      existing.set(key, sha);
      created.push({ref, sha});
      return {data: {ref, object: {sha}}};
    },
  }}};
  const core = {info: () => {}};
  return {github, core, created, existing};
}

test('publishing tags every crate at the release commit and is idempotent', async () => {
  const plan = planOf([{name: 'aster_forge_db', version: '0.1.0-beta.1'}, {name: 'aster_forge_audit', version: '0.1.0-beta.1'}]);
  const harness = tagHarness({refs: {'tags/aster_forge_audit/0.1.0-beta.1': sha}});
  await tagRelease({...harness, context: {repo}, sha, plan});
  assert.deepEqual(harness.created, [{ref: 'refs/tags/aster_forge_db/0.1.0-beta.1', sha}]);
});

test('an existing tag at another commit fails without moving it', async () => {
  const plan = planOf([{name: 'aster_forge_db', version: '0.1.0-beta.1'}]);
  const other = 'b'.repeat(40);
  const harness = tagHarness({refs: {'tags/aster_forge_db/0.1.0-beta.1': other}});
  await assert.rejects(
    tagRelease({...harness, context: {repo}, sha, plan}),
    /already points at/,
  );
  assert.deepEqual(harness.created, []);
});

test('a concurrent tag creation accepts the same commit and rejects another', async () => {
  const plan = planOf([{name: 'aster_forge_db', version: '0.1.0-beta.1'}]);
  const raceSame = tagHarness({createError: {status: 422}});
  raceSame.github.rest.git.getRef = async () => ({data: {object: {sha}}});
  await tagRelease({...raceSame, context: {repo}, sha, plan});
  const raceOther = tagHarness({createError: {status: 422}});
  raceOther.github.rest.git.getRef = async () => ({data: {object: {sha: 'c'.repeat(40)}}});
  await assert.rejects(tagRelease({...raceOther, context: {repo}, sha, plan}), /already points at/);
});

test('tagging requires a full release SHA and rethrows unexpected API errors', async () => {
  const plan = planOf([{name: 'aster_forge_db', version: '0.1.0-beta.1'}]);
  const harness = tagHarness();
  for (const bad of ['', 'abc123', 'a'.repeat(39), 'a'.repeat(41)]) {
    await assert.rejects(tagRelease({...harness, context: {repo}, sha: bad, plan}), /full commit SHA/);
  }
  const failing = tagHarness();
  failing.github.rest.git.getRef = async () => { const error = new Error('GitHub unavailable'); error.status = 500; throw error; };
  await assert.rejects(tagRelease({...failing, context: {repo}, sha, plan}), /GitHub unavailable/);
  assert.deepEqual(harness.created, []);
});
