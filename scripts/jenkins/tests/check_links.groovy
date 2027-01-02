// Run with Groovy from the repository root. No controller or GitHub token required.
import groovy.json.JsonOutput
import groovy.json.JsonSlurper

def env = [TG_BOOTSTRAP_LOAD: 'true', PLAN_REQUEST: 'gh-42-2', CI_SOURCE: 'github',
           TGOSKITS_GITHUB_APP: 'test', JOB_NAME: 'TGOSKits/Common/tgoskits-ci', BUILD_NUMBER: '68',
           BUILD_URL: 'http://internal.invalid:8080/job/example/68/']
def shell = new GroovyShell(new Binding([env: env, currentBuild: [startTimeInMillis: 0L]]))
def pipeline = shell.evaluate(new File('scripts/jenkins/pipelines/pipeline.groovy'))
def publisher = shell.evaluate(new File('scripts/jenkins/pipelines/common/checks.groovy'))
def sent = []
def sha = 'a' * 40
pipeline.metaClass.usernamePassword = { Map opts -> opts }
pipeline.metaClass.withCredentials = { List opts, Closure body -> body() }
pipeline.metaClass.writeJSON = { Map opts -> JsonOutput.toJson(opts.json) }
pipeline.metaClass.readJSON = { Map opts -> new JsonSlurper().parseText(opts.text) }
pipeline.metaClass.httpRequest = { Map opts ->
    assert !opts.requestBody.contains('internal.invalid')
    def payload = new JsonSlurper().parseText(opts.requestBody)
    def check = opts.httpMode == 'POST' ? payload : sent.last() + payload
    sent << check
    [content: JsonOutput.toJson(check + [id: 42])]
}

def child = [project: 'TGOSKits/StarryOS/tgoskits-starryos', number: 43, result: 'FAILURE']
def plan = [stage: 'Tests', phases: ['starry'], plan: [['starry','boot','Boot']]]
def parent = [children: ['tgoskits-starryos': child], progress: plan]
def base = 'https://jenkins.rcoreos.com/job/TGOSKits/job/'
def starry = base + 'StarryOS/job/tgoskits-starryos/43/'
env.CI_EVENT = 'pull_request'
pipeline.githubCheck(sha, 'Jenkins / CI', parent)
assert !sent.last().actions
pipeline.githubCheck(sha, 'Jenkins / CI', parent, '42', 'failure')
assert sent.last().actions*.identifier == ['failed-68','all-68']
assert sent.last().actions*.label == ['Re-run failed jobs', 'Re-run all jobs']
assert sent.last().actions.every { sent.last().output.summary.contains(it.label) }
assert sent.last().output.text.contains('"repository":true')
pipeline.githubCheck(sha, 'Jenkins / CI', parent, '42', 'success')
assert sent.last().actions*.identifier == ['all-68']
assert !sent.last().output.summary.contains('Re-run failed jobs')
assert sent.last().output.text.contains('"plan":[["starry","boot","Boot"]]')
assert sent.last().output.text.contains('"build":"68"')
assert sent.last().details_url == base + 'Common/job/tgoskits-ci/68/console'
assert sent.last().output.summary.startsWith('[Console Output](' + sent.last().details_url + ')')
assert sent.last().output.summary.contains("[Console Output](${starry}console)")
assert sent.last().output.summary.contains("[#43](${starry})")

def progressPlan = [stage:'Tests', phases:['static','starry'], plan:[['static','lint','Lint'],['starry','boot','Boot']]]
def waiting = pipeline.controllerOutput(sha, [:], progressPlan, '').summary
assert waiting.contains('0/2 completed') && waiting.contains('1 queued or running') && waiting.contains('1 waiting')
def complete = pipeline.controllerOutput(sha, ['tgoskits-preflight':child + [result:'SUCCESS'],
    'tgoskits-starryos':child + [result:'SUCCESS']], progressPlan, 'success').summary
assert complete.contains('2/2 completed') && complete.contains('✅ Passed') && !complete.contains('waiting')
env.JOB_NAME = child.project
env.BUILD_NUMBER = child.number.toString()
def nodes = [[name: 'tg-check-other', id: '11'], [name: 'tg-check-boot', id: '829']]
def lookups = []
publisher.metaClass.readJSON = { Map opts -> new JsonSlurper().parseText(opts.text) }
publisher.metaClass.httpRequest = { Map opts ->
    lookups << opts.url
    assert !opts.customHeaders && !opts.authentication
    def data = opts.url == starry + 'wfapi/describe' ?
        [stages: [[name: 'boot', id: '194']]] : [stageFlowNodes: nodes]
    [content: JsonOutput.toJson(data)]
}
def rows = [[phase: 'starry', id: 'boot', result: 'pending']]
env.PARENT_BUILD = '68'
def name = publisher.checkName(rows[0])
assert name == 'StarryOS / boot'
def group = [rows: rows, publisher: publisher]
// A short test may finish before the first registration reaches GitHub.
def fast = [phase:'starry', id:'boot', result:'success', logArchived:true, note:'ok']
pipeline.githubCheck(sha, name, [rows:[fast], publisher:publisher])
assert sent.last().status == 'in_progress'
assert sent.last().output.text == '<!-- tgoskits:v1 [["boot","pending","-"]] -->'
assert !sent.last().output.summary.contains('/artifact/') && !lookups
assert fast.result == 'success'
def id = pipeline.githubCheck(sha, name, group)
assert sent.last().details_url == starry + 'console'
assert !sent.last().output.summary.contains('/artifact/')
assert sent.last().output.summary.contains('Waiting for an executor')
assert !lookups
rows[0] += [result: 'running', note: 'executing']
pipeline.githubCheck(sha, name, group, id)
assert sent.last().output.summary.contains('Executing tests')
assert lookups == [starry + 'wfapi/describe', starry + 'execution/node/194/wfapi/describe']
assert sent.last().output.summary.contains("[Logs](${starry}execution/node/829/log/)")
rows[0] += [result: 'success', note: '-', logArchived: true, diagnostics: ['Rust tests - 4 passed, 0 failed, 0 ignored', 'command 7.12s']]
pipeline.githubCheck(sha, name, group, id, 'success')
def check = sent.last()
assert check.conclusion == 'success'
assert lookups.size() == 2
assert check.output.summary.contains('4 passed')
assert !check.output.summary.contains('`-`')
def ok = publisher.checkOutput([id:'std', result:'success', note:'83s · Rust tests - 4 passed, 0 failed, 0 ignored',
    diagnostics:['Rust tests - 4 passed, 0 failed, 0 ignored', 'queue 1.00s, checkout 3.00s, command 79.00s', 'sccache hits 12, misses 2']], sha).summary
assert ok.count('4 passed') == 1 && ok.contains('queue 1.00s · checkout 3.00s · command 79.00s')
assert ok.indexOf('sccache') > ok.indexOf('<details>') && ok.indexOf('<details>') > ok.indexOf('4 passed')
assert check.output.summary.contains('command 7.12s')
assert check.output.summary.contains('/829/log/')
assert check.output.summary.readLines().first().contains("(${starry}artifact/target/jenkins/checks/boot/test.log)")
assert check.output.summary.startsWith("[Console Output](${starry}console)")
assert check.actions[0].identifier == 'rerun-43'
assert check.output.text == '<!-- tgoskits:v1 [["boot","success","-"]] -->'
rows[0] += [result: 'failure', logArchived: false, diagnostics: ['@E0308 tools/example.rs:1', 'disk full', 'L33 ERROR disk full', 'L34 <unsafe>', '---', 'command 8.00s']]
pipeline.githubCheck(sha, name, group, id, 'failure')
assert !sent.last().output.summary.contains('boot/test.log')
assert !sent.last().output.containsKey('annotations')
pipeline.githubCheck(sha, name, group, id, 'failure')
assert !sent.last().output.containsKey('annotations')
def summary = sent.last().output.summary
assert summary.contains('**Failure details**')
assert summary.contains('Jenkins / CI') && summary.contains("/commit/${sha}/checks")
assert summary.contains('[`E0308 · tools/example.rs:1`](https://github.com/rcore-os/tgoskits/blob/' + sha + '/tools/example.rs#L1)')
assert summary.count('❌ Failed') == 1
assert summary.contains('<details><summary>Build log')
assert summary.indexOf('disk full') < summary.indexOf('<details>')
assert summary.contains('L33 ERROR disk full') && !summary.contains('<unsafe>')
assert summary.contains('1 line') && summary.contains('command 8.00s')
def longLog = (1..75).collect { "L${it} milestone".toString() } + ['L76 ERROR disk full']
def pythonFailure = publisher.checkOutput([id:'ci-config', result:'failure',
    diagnostics:['tools/ci/test_ci_push_base.py:278', 'other/test_case.py:3']], sha).summary
assert pythonFailure.contains('https://github.com/rcore-os/tgoskits/blob/' + sha + '/tools/ci/test_ci_push_base.py#L278')
assert !pythonFailure.contains('/other/test_case.py#L3')
def folded = publisher.checkOutput([id:'boot', result:'failure', diagnostics:longLog], sha).summary
assert folded.contains('50 of 76 lines') && folded.contains('L76 ERROR disk full')
assert folded.readLines().count { it.startsWith('L') } == 50
def casePanel = publisher.checkOutput([id:'smoke', result:'failure', diagnostics:[
    'PASS qemu/riscv64/aia', 'FAIL qemu/riscv64/aplic', '---', 'queue 1s', 'checkout 3s', 'command 90s']], sha).summary
assert casePanel.indexOf('qemu/riscv64/aplic') < casePanel.indexOf('qemu/riscv64/aia')
assert casePanel.contains('<details><summary>Passed cases (1)')
assert casePanel.contains('queue 1s · checkout 3s · command 90s')
nodes << [name: 'tg-check-boot', id: '830']
assert !publisher.stepLog(starry, [id:'boot'])
publisher.metaClass.httpRequest = { Map opts -> throw new IOException('offline') }
assert !publisher.stepLog(starry, [id:'boot'])
assert sent.last().actions[0].identifier == 'rerun-43'

env.JOB_NAME = 'TGOSKits/../unexpected'
pipeline.githubCheck(sha, name, group)
assert sent.last().details_url == "https://github.com/rcore-os/tgoskits/commit/${sha}/checks"
assert !sent.last().output.summary.contains('unexpected')


// Repository events do not need an Actions run to observe a newer revision.
env.TG_PR_NUMBER = '17'
env.TG_PR_TARGET = 'dev'
def tip = sha
def prState = 'open'
def targetBranch = 'dev'
def watchedTargets = null
pipeline.metaClass.httpRequest = { Map opts ->
    def data
    if (opts.url.endsWith('/pulls/17')) {
        if (watchedTargets != null) { assert watchedTargets : 'Retargeted PR continued running' }
        def target = watchedTargets == null ? targetBranch : watchedTargets.remove(0)
        data = [number: 17, state: prState, base: [ref: target], head: [sha: tip]]
    } else if (opts.url.endsWith('/git/ref/heads/jenkins-test')) {
        data = [ref: 'refs/heads/jenkins-test', object: [sha: tip]]
    } else {
        assert env.CI_EVENT == 'workflow_dispatch' && opts.url.endsWith('/actions/runs/42/attempts/2')
        data = [id:42, run_attempt:2, head_sha:sha, conclusion:'cancelled']
    }
    [content: JsonOutput.toJson(data)]
}
assert !pipeline.workflowCancelled(sha)
targetBranch = 'main'
assert pipeline.workflowCancelled(sha)
targetBranch = 'dev'
prState = 'closed'
assert pipeline.workflowCancelled(sha)
prState = 'open'
watchedTargets = ['dev', 'main']
pipeline.metaClass.parallel = { Map branches -> branches.cancellation() }
pipeline.metaClass.sleep = { Map opts -> assert opts.time > 0 }
pipeline.metaClass.error = { String reason -> throw new IllegalStateException(reason) }
try {
    pipeline.watchWorkflow(sha, {}, {}, [:], [:])
    assert false
} catch (IllegalStateException stopped) {
    assert stopped.message.contains('superseded') && watchedTargets.isEmpty()
}
watchedTargets = null
tip = 'b' * 40
assert pipeline.workflowCancelled(sha)
env.CI_EVENT = 'push'
env.GIT_CI_BRANCH = 'jenkins-test'
assert pipeline.workflowCancelled(sha)
env.GIT_CI_BRANCH = 'dev'
assert !pipeline.workflowCancelled(sha)
env.CI_EVENT = 'workflow_dispatch'
assert pipeline.workflowCancelled(sha)
assert !pipeline.workflowCancelled(tip)

env.JENKINS_APP_SLUG = 'test-app'
def record = [head_sha: sha, external_id: 'gh-42-1', app: [slug: 'test-app'],
              output: [text: 'evidence', summary: 'presentation']]
def deliveries = 0
pipeline.metaClass.httpRequest = { Map opts ->
    deliveries++
    def page = (deliveries - 1) % 2 + 1
    assert opts.url.endsWith("filter=all&per_page=100&page=${page}")
    def unrelated = record + [external_id: 'gh-420-1']
    def batch = page == 1 ? (1..100).collect { unrelated + [id: it] } :
        [deliveries == 4 ? unrelated + [id: 100] : record + [id: 101]]
    [content: JsonOutput.toJson([total_count: (deliveries == 2 ? 102 : 101), check_runs: batch])]
}
def records = pipeline.retryEvidence(sha)
assert deliveries == 6
assert records.size() == 1
assert records[0].output == [text: 'evidence']

// The PR identity survives direct and hybrid retries without becoming a branch checkout.
def baseSha = 'b' * 40
for (String suffix : ["pull_request:${baseSha}::refs/pull/17/head:target=dev", "full:${sha}:${baseSha}:refs/pull/17/head:target=dev:retry=11.1.lint"]) {
    def values = []
    def bootstrap = new GroovyShell(new Binding([
        params: [CI_REF: "ci:${sha}:gh-42-2:${suffix}".toString()],
        env: [JOB_BASE_NAME: 'tgoskits-ci'],
        currentBuild: [getBuildCauses: { String type -> [] }],
        timeout: { Map options, Closure body -> },
        withEnv: { List fields, Closure body -> values.addAll(fields.collect { it.toString() }) },
        error: { String message -> throw new AssertionError(message) }
    ]))
    bootstrap.evaluate(new File('scripts/jenkins/pipelines/bootstrap.groovy'))
    if (suffix.startsWith('full:')) {
        assert values.containsAll(['TG_HYBRID_PLAN=full', "SINCE_REF=${sha}".toString()])
    }
    assert values.containsAll(['TG_PR_NUMBER=17', 'TG_PR_TARGET=dev', 'CI_REF=', 'GIT_CI_BRANCH=', 'CI_EVENT=pull_request'])
}

// Start the task pool before contacting GitHub. Even if the publisher never
// gets to run, a sibling cancelled before it got an executor needs a terminal Check.
def cases = [[id: 'first'], [id: 'second']]
def events = []
publisher.metaClass.parallel = { Map branches ->
    if (branches.tests) { assert events.empty; branches.tests() }
    else { cases[0].result = 'failure'; throw new IllegalStateException('failed') }
}
publisher.metaClass.retry = { int times, Closure body -> body() }
try {
    publisher.runChecks([first: {}, second: {}], cases) { row, run, status ->
        events << [row.id, run, status]
        return 'run-' + row.id
    }
    assert false
} catch (IllegalStateException expected) {
    assert expected.message == 'failed'
}
assert events == [['first', '', ''], ['first','run-first','failure'], ['second', '', ''], ['second','run-second','cancelled']]

// Failed items must link to this exact attempt, even when a SHA has older results.
def failedRun = [external_id:'gh-42-2', name:'StarryOS / boot', id:78, status:'completed', conclusion:'failure']
pipeline.metaClass.retryEvidence = { String revision -> [failedRun,
    failedRun + [id:79, external_id:'gh-42-1'], failedRun + [id:80, name:'StarryOS / other']] }
def failedReport = pipeline.controllerOutput(sha, parent.children, plan, 'failure').summary
assert failedReport.contains('[StarryOS / boot](https://github.com/rcore-os/tgoskits/runs/78)')
assert !failedReport.contains('/runs/79') && !failedReport.contains('/runs/80')
def marked = publisher.checkOutput([id:'boot', result:'failure',
    diagnostics:['@E0308 tools/example.rs:1', '@E0308 ../tmp.rs:4', '@rustc tools/example.rs:0']], sha)
assert marked.summary.count('/blob/') == 1
assert marked.summary.contains('E0308 · tools/example.rs:1')
assert !marked.summary.contains('../tmp.rs')

assert pipeline.controllerOutput(sha, parent.children, plan, 'failure').data.failed_phases == ['starry']

// A lost response after creation must reuse the exact Check, never POST twice.
env.JOB_NAME = child.project
env.BUILD_NUMBER = '43'
env.JENKINS_APP_SLUG = 'ci'
def posts = 0
def indexed = []
pipeline.metaClass.httpRequest = { Map opts ->
    assert opts.httpMode == 'POST'
    posts++
    throw new IOException('connection lost')
}
pipeline.metaClass.sleep = { Map opts -> }
pipeline.metaClass.readRetryEvidence = { String revision -> indexed }
indexed.addAll([[name:name, external_id:'gh-42-1', id:41, status:'in_progress'],
                [name:name, external_id:'gh-42-2', id:42, status:'in_progress']])
assert pipeline.githubCheck(sha, name, group) == '42'
assert posts == 1

// A temporary registration outage cannot suppress any test.
def ran = false
def attempts = 0
def finalized = []
publisher.metaClass.echo = { String text -> }
publisher.metaClass.parallel = { Map branches ->
    if (branches.tests) {
        assert !attempts
        // Finish the parallel tests on the first publisher poll.
        publisher.metaClass.sleep = { Map opts -> assert !ran; branches.tests() }
        branches.publish()
    } else { ran = true; cases.each { it.result = 'success' } }
}
cases.each { it.result = null }
publisher.runChecks([first:{}, second:{}], cases) { row, run, status ->
    if (!run && ++attempts == 1) { throw new IOException('temporary') }
    if (run) { finalized << [row.id, status] }
    return 'run-' + row.id
}
assert ran && finalized == [['first','success'],['second','success']]

indexed << [name:name, external_id:'gh-42-2', id:43, status:'in_progress']
pipeline.metaClass.error = { String reason -> throw new IllegalStateException(reason) }
try {
    pipeline.githubCheck(sha, name, group)
    assert false
} catch (IllegalStateException expected) {
    assert expected.message.contains('unique active')
}
assert posts == 1

// A new mainline image may still be publishing. Only probes occupy a node.
def onNode = false
def imageAttempts = 0
def probes = new GroovyShell(new Binding([
    timeout: { opts, body -> assert opts.time == 12; body() },
    sleep: { opts -> assert !onNode && opts.time > 0 },
    node: { label, body -> onNode = true; try { return body() } finally { onNode = false } },
    dir: { path, body -> assert onNode; body() },
    pwd: { opts -> assert opts.tmp; '/tmp/ci' }, deleteDir: { -> assert onNode },
    unstash: { key -> assert key == 'image-inputs' },
    sh: { cmd -> assert onNode && cmd.endsWith('docker_images.py probe'); imageAttempts++ },
    readJSON: { opts -> imageAttempts == 1 ? [:] :
        [standard:'base@sha256:' + 'a'*64, lvz:'lvz@sha256:' + 'b'*64] },
    env: [TG_BOOTSTRAP_LOAD:'true']
])).evaluate(new File('scripts/jenkins/pipelines/common/plan.groovy'))
def pins = probes.awaitPublishedImages('pool', 12)
assert imageAttempts == 2 && !onNode
assert pins == ['TGOSKITS_STANDARD_DIGEST=sha256:' + 'a'*64, 'TGOSKITS_LVZ_DIGEST=sha256:' + 'b'*64]

// A long check must yield the shared dispatcher slot before touching a workspace.
def primary = 'qcls1-01'
def secondary = 'qcls2-01'
def spare = 'qcls2-02'
def workers = [secondary, spare, primary]
def assigned = [TG_BOOTSTRAP_LOAD:'true', TGOSKITS_WEBHOOK_AGENT:"${primary} || ${secondary}", EXECUTOR_NUMBER:'3']
def placements = []
def touched = []
def allocations = { label ->
    if (label == 'linux') { return workers }
    if (label == '(linux) && (qcls1-01 || qcls2-01)') { return workers - spare }
    assert label in ['(linux) && !qcls1-01', '(linux) && !qcls2-01']
    workers - label.split('!')[1]
}
def pool = new GroovyShell(new Binding([
    env: assigned, nodesByLabel: { opts -> allocations(opts.label.toString()) },
    node: { label, body ->
        assert !assigned.NODE_NAME
        assigned.NODE_NAME = allocations(label.toString()).last()
        try { body() } finally { assigned.remove('NODE_NAME') }
    },
    pwd: { opts -> '/tmp/workspace' }, dir: { path, body -> body() },
    deleteDir: {}, withEnv: { values, body -> body() },
    sh: { opts -> touched << assigned.NODE_NAME; '' }
])).evaluate(new File('scripts/jenkins/pipelines/pipeline.groovy'))
def activity = { placements << assigned.NODE_NAME }
pool.temporaryNode('linux', [id:'test'], activity)
assert placements == [spare] && touched.toSet() == [spare] as Set
pool.temporaryNode('linux', activity)
assigned.EXECUTOR_NUMBER = '2'
pool.temporaryNode('linux', [id:'test'], activity)
assigned.EXECUTOR_NUMBER = '3'
workers = [primary, spare, secondary]
pool.temporaryNode('linux', [id:'test'], activity)
assert placements == [spare, primary, primary, secondary]
workers = [spare, secondary]
try {
    pool.temporaryNode('linux', [id:'test']) {
        activity()
        throw new InterruptedException('cancelled')
    }
    assert false
} catch (InterruptedException stop) {
    assert stop.message == 'cancelled'
}
workers = [primary]
pool.temporaryNode('linux', [id:'test'], activity)
assert placements == [spare, primary, primary, secondary, spare, primary] && !assigned.NODE_NAME

// Exercise the runner through the same workspace lease used for real stages.
// A timeout must still publish the report and archive this check's log.
def runnerEnv = [CHECK_ID:'std-tests', JOB_KEY:'checks/std-tests']
def published = []
def exitCode = 0
pool.metaClass.checkoutRevision = { String revision -> assert revision == sha }
def runner = new GroovyShell(new Binding([
    env:runnerEnv, pwd:{ -> '/ci' }, withEnv:{ values, body -> body() },
    parallel:{ tasks -> tasks['std-tests']() }, stage:{ label, body -> body() },
    unstash:{ key -> assert key == 'matrix' }, timeout:{ opts, body -> body() },
    error:{ text -> throw new IllegalStateException(text.toString()) },
    sh:{ opts ->
        if (opts instanceof Map && opts.label) {
            assert opts.script.contains('scripts/jenkins/runtime/run_check.py')
            return exitCode
        }
        if (opts instanceof Map) { assert opts.script.contains('reports/junit.py') }
        return 0
    },
    junit:{ opts -> published << opts.testResults.toString() },
    archiveArtifacts:{ opts -> published << opts.artifacts.toString() }
])).evaluate(new File('scripts/jenkins/pipelines/common/runner.groovy'))
for (int code : [0, 124]) {
    published.clear()
    exitCode = code
    def item = [label:'linux', id:'std-tests', phase:'workspace', minutes:5]
    try {
        runner.runRows(pool, [mode:'main', rows:[item], sha:sha])
        assert code == 0 && item.result == 'success'
    } catch (IllegalStateException failure) {
        assert code == 124 && item.result == 'timed_out' && failure.message.contains('timed out')
    }
    assert published == ['target/jenkins/checks/std-tests/report.xml', 'target/jenkins/checks/std-tests/*.*']
    assert !assigned.NODE_NAME
}
println 'Check links, retry records, executor allocation and reporting OK'
