// Exercise the same event filter that Jenkins installs on first run.
def trigger
def shell = new GroovyShell(new Binding([
    env: [:], properties: { args -> trigger = args[1][0] },
    logRotator: { args -> args }, buildDiscarder: { args -> args }, pipelineTriggers: { args -> args }
]))
def render = ['python3', '-B', '-c', "import sys; sys.path.insert(0, 'scripts/jenkins'); import deploy; print(deploy.webhook_script())"].execute()
def script = render.text
assert render.waitFor() == 0
shell.evaluate(script)
assert trigger.genericVariables.any { it.key == "HOOK_CHECK" }
assert trigger.tokenCredentialId == 'tgoskits-hook-token'
def accept = { Map values ->
    def text = trigger.regexpFilterText
    ([HOOK_REPO: 'rcore-os/tgoskits'] + values).each { key, value ->
        text = text.replace('$' + key, value)
    }
    text.replaceAll('[$]HOOK_[A-Z]+', '') ==~ trigger.regexpFilterExpression
}
def push = [HOOK_REF: 'refs/heads/jenkins-test', HOOK_AFTER: 'a' * 40]
assert accept(push)
assert !accept(push + [HOOK_AFTER: '0' * 40])
assert !accept(push + [HOOK_REF: 'refs/heads/other'])
assert !accept(push + [HOOK_REPO: 'fork/tgoskits'])
def pr = [HOOK_ACTION: 'synchronize', HOOK_TARGET: 'dev', HOOK_FORK: 'rcore-os/tgoskits']
assert accept(pr)
assert accept(pr + [HOOK_ACTION: 'edited', HOOK_PREVIOUS: 'main'])
assert !accept(pr + [HOOK_ACTION: 'edited'])
assert accept(pr + [HOOK_AFTER: 'a' * 40])
assert !accept(pr + [HOOK_FORK: 'fork/tgoskits'])
assert !accept(pr + [HOOK_ACTION: 'closed'])
def job = [HOOK_ACTION: 'in_progress', HOOK_ATTEMPT: '1', HOOK_NAME: 'Jenkins / On demand']
assert accept(job)
assert !accept(job + [HOOK_NAME: 'CI Configuration'])
assert !accept(job + [HOOK_NAME: 'Select CI'])
assert !accept(job + [HOOK_NAME: 'Verify Preflight'])
assert accept(job + [HOOK_NAME: 'Verify Preflight', HOOK_ATTEMPT: '2'])
assert !accept(job + [HOOK_ACTION: 'completed'])
assert accept([HOOK_ACTION: 'requested_action', HOOK_CHECK: '123'])
assert accept([HOOK_ACTION: 'rerequested', HOOK_CHECK: '123'])
assert !accept([HOOK_ACTION: 'completed', HOOK_CHECK: '123'])
println 'Webhook registration and event filter OK'

// Exercise the rendered job, including the executor boundary around the child build.
def variables = [HOOK_ACTION: 'requested_action', HOOK_CHECK: '7', HOOK_REQUEST: 'gh-42-1',
                 TGOSKITS_WEBHOOK_AGENT: 'trusted', TGOSKITS_GITHUB_APP: 'app', JENKINS_APP_SLUG: 'ci']
def stages = []
def waits = []
def onAgent = false
def harness = new GroovyShell(new Binding([
    env: variables, currentBuild: [startTimeInMillis: System.currentTimeMillis()],
    properties: { args -> assert false : 'Delivery rewrote job properties' },
    echo: { message -> waits << message.toString() },
    logRotator: { args -> args },
    buildDiscarder: { args -> args }, pipelineTriggers: { args -> args },
    lock: { opts, body -> assert opts.resource == 'github-replay-42'; body() },
    node: { label, body ->
        assert label == 'trusted' && !onAgent
        onAgent = true
        try { return body() } finally { onAgent = false }
    },
    timeout: { opts, body -> body() }, retry: { n, body -> body() },
    withEnv: { fields, body -> stages.addAll(fields.findAll { it.startsWith('REPLAY_') }); body() },
    withCredentials: { opts, body -> body() }, usernamePassword: { args -> args }, string: { args -> args },
    deleteDir: {}, writeFile: { opts -> }, sh: { cmd -> assert onAgent },
    fileExists: { path -> stages.size() == 1 },
    readFile: { path -> 'TGOSKits/Common/tgoskits-workspace\n68\nfmt\n' + ('a' * 40) + '\n' },
    parallel: { branches -> branches.each { key, task -> task() } },
    waitForBuild: { opts ->
        assert !onAgent && opts.runId == 'test#44' && opts.propagateAbort
        [result:'SUCCESS']
    },
    build: { opts ->
        assert opts.waitForStart
        assert !onAgent && opts.job == '/TGOSKits/Common/tgoskits-workspace'
        assert opts.parameters == [[name:'PARENT_BUILD', value:'68'], [name:'CHECK_ID', value:'fmt']]
        [number: 44, externalizableId: 'test#44']
    }
]))
def ready = harness.context.getVariable('readFile')
harness.setVariable('sleep', { opts -> assert !onAgent && opts.time > 0 })
harness.setVariable('fileExists', { path -> stages.size() <= 2 })
harness.setVariable('readFile', { path -> stages.size() == 1 ? 'wait\n' : ready(path) })
harness.evaluate(script)
assert stages.remove(0) == 'REPLAY_MODE=prepare'
harness.setVariable('readFile', ready)
harness.setVariable('fileExists', { path -> stages.size() == 1 })
assert stages == ['REPLAY_MODE=prepare', 'REPLAY_MODE=started', 'REPLAY_BUILD=44', 'REPLAY_MODE=finish', 'REPLAY_RESULT=SUCCESS', 'REPLAY_BUILD=44', 'REPLAY_MODE=evidence', 'REPLAY_PROJECT=TGOSKits/Common/tgoskits-workspace', 'REPLAY_KEY=fmt']

// A transient failure linking the running child must not start a second build.
stages.clear()
def children = 0
def buildChild = harness.getVariable('build')
harness.setVariable('build', { opts -> children++; buildChild(opts) })
harness.setVariable('retry', { n, body ->
    try { body() } catch (IllegalStateException failure) {
        assert n > 1 && !onAgent
        body()
    }
})
harness.setVariable('sh', { cmd ->
    assert onAgent
    if (stages.takeRight(2) == ['REPLAY_MODE=started', 'REPLAY_BUILD=44'] && stages.count('REPLAY_MODE=started') == 1) {
        throw new IllegalStateException('temporary Check API failure')
    }
})
harness.evaluate(script)
assert children == 1
assert stages.count('REPLAY_MODE=started') == 2
assert stages.count('REPLAY_MODE=finish') == 1 && stages.contains('REPLAY_RESULT=SUCCESS')

stages.clear()
harness.setVariable('readFile', { path -> throw new InterruptedException('cancelled during registration') })
try {
    harness.evaluate(script)
    assert false
} catch (InterruptedException expected) {
    assert stages.contains('REPLAY_MODE=finish') && stages.contains('REPLAY_RESULT=ABORTED')
}

// The deployed replay uses the same trusted renderer as an ordinary check.
def embedded = (script =~ /file: 'checks.groovy', encoding: 'Base64', text: '([^']+)'/)[0][1]
def renderer = new GroovyShell().evaluate(new String(embedded.decodeBase64(), 'UTF-8'))
def report = renderer.checkOutput([id:'lint', result:'failure', note:'exit 1',
    diagnostics:['@E0308 tools/example.rs:1', 'L123 cargo failed', '---', 'QEMU - boot 4s']], 'a'*40)
assert report.summary.contains('<details><summary>Build log')
assert report.summary.contains('<details><summary>Metrics')
assert report.summary.contains('/tools/example.rs#L1')

renderer.metaClass.httpRequest = { Map opts ->
    assert opts.authentication == 'tgoskits-webhook-jenkins'
    assert opts.url.startsWith('https://jenkins.rcoreos.com/job/TGOSKits/job/Common/job/tgoskits-workspace/44/')
    [content: opts.url.contains('execution/node') ? '{"stageFlowNodes":[{"name":"tg-check-fmt","id":"829"}]}' :
        '{"stages":[{"name":"fmt","id":"8"}]}']
}
renderer.metaClass.readJSON = { Map opts -> new groovy.json.JsonSlurper().parseText(opts.text) }
harness.setVariable('fileExists', { path -> path == 'evidence.json' })
harness.setVariable('load', { path -> renderer })
harness.setVariable('readJSON', { opts -> ['exit 1', '@E0308 tools/example.rs:1', 'L123 cargo failed', '---', 'QEMU - boot 4s'] })
def deployed = harness.parse(script)
onAgent = true
def rendered = deployed.renderReplay(['TGOSKits/Common/tgoskits-workspace','68','fmt','a'*40], '44', 'FAILURE')
onAgent = false
assert rendered.data == [['fmt', 'failure', 'exit 1']]
def replayUrl = 'https://jenkins.rcoreos.com/job/TGOSKits/job/Common/job/tgoskits-workspace/44/'
assert rendered.summary.startsWith("[Console Output](${replayUrl}console)")
assert rendered.summary.contains("[Logs](${replayUrl}execution/node/829/log/)")
assert rendered.summary.contains("[test.log](${replayUrl}artifact/target/jenkins/checks/fmt/test.log)")
assert rendered.summary.contains("[Jenkins #44](${replayUrl})")
assert rendered.summary.contains('/tools/example.rs#L1')

// A push and its PR acquire the same lock without consulting a workflow job.
def replies = []
def dispatches = []
def locks = []
harness.setVariable('readFile', { path -> replies.remove(0) })
harness.setVariable('fileExists', { path -> true })
harness.setVariable('sleep', { opts -> assert !onAgent })
harness.setVariable('lock', { opts, body -> locks << opts.resource.toString(); body() })
harness.setVariable('withEnv', { fields, body ->
    dispatches << fields.collect { it.toString() }.findAll { it.startsWith('HOOK_') || it.startsWith('HANDOFF_') }
    body()
})
for (event in [push + [HOOK_ACTION: ''], pr + [HOOK_PR: '12', HOOK_HEAD: 'a' * 40, HOOK_AFTER: 'a' * 40],
               [HOOK_CHECK_NAME:'Jenkins / CI']]) {
    dispatches.clear()
    waits.clear()
    replies.addAll(['cXVldWVk', ''])
    harness.setVariable('env', variables + event)
    harness.evaluate(script)
    assert replies.empty && dispatches == [[], ['HANDOFF_STATE=cXVldWVk']]
    assert waits.any { it ==~ /Webhook executor wait [0-9]+ ms, elapsed [0-9]+ ms/ }
}
assert locks == ['github-commit-' + 'a' * 40, 'github-commit-' + 'a' * 40, 'github-replay-42']

// Poll the original submission on fresh agent allocations, outside node during sleep.
dispatches.clear()
def counters = []
replies.addAll(['PROBE_MODE', 'PROBE_CHECKS', 'PROBE_CHECKS', 'PROBE_DRAIN', 'PROBE_INPUTS', 'wait', 'cXVldWVk', 'YnVpbGQ=', ''])
harness.setVariable('env', variables + job + [HOOK_RUN: '42', HOOK_JOB: '8'])
harness.setVariable('lock', { opts, body -> assert opts.resource == 'github-42'; body() })
harness.setVariable('withEnv', { fields, body ->
    counters << fields.collect { it.toString() }.findAll { it.startsWith('PROBE_') }
    dispatches << fields.collect { it.toString() }.findAll { it.startsWith('HANDOFF_STATE=') }
    body()
})
harness.evaluate(script)
assert counters[5].sort() == ['PROBE_CHECKS=2','PROBE_DRAIN=1','PROBE_INPUTS=1','PROBE_MODE=1']
assert counters[5] == counters[6].sort() && counters.last().empty
assert dispatches == [[], [], [], [], [], [], [], ['HANDOFF_STATE=cXVldWVk'], ['HANDOFF_STATE=YnVpbGQ=']]
assert replies.empty

// Interrupting the off-node sleep must clean up the same submission, never submit another.
dispatches.clear()
replies.addAll(['cXVldWVk', ''])
harness.setVariable('sleep', { opts -> assert !onAgent; throw new InterruptedException('stop pending dispatch') })
harness.setVariable('withEnv', { fields, body ->
    dispatches << fields.collect { it.toString() }.findAll { it.startsWith('HANDOFF_') }
    body()
})
try {
    harness.evaluate(script)
    assert false
} catch (InterruptedException expected) {
    assert expected.message == 'stop pending dispatch'
}
assert replies.empty && dispatches == [[], ['HANDOFF_STATE=cXVldWVk', 'HANDOFF_CANCEL=true']]
