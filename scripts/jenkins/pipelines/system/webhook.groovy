// The renderer is bundled at deployment. Never load a script from a build artifact.
def renderReplay(List selection, String number, String outcome) {
    withEnv(["REPLAY_MODE=evidence", "REPLAY_PROJECT=${selection[0]}", "REPLAY_KEY=${selection[2]}"]) {
        sh 'python3 -I -B dispatcher.pyz'
    }
    if (!fileExists('evidence.json')) { return }
    def lines = readJSON(file: 'evidence.json', returnPojo: true)
    writeFile file: 'checks.groovy', encoding: 'Base64', text: '@CHECK_RENDERER@'
    def publisher = load 'checks.groovy'
    def status = [SUCCESS:'success', ABORTED:'cancelled'][outcome] ?: 'failure'
    def row = [id: selection[2], result: status, note: lines[0], diagnostics: lines.drop(1)]
    row.logArchived = true
    String url = "https://jenkins.rcoreos.com/job/${selection[0].replace('/', '/job/')}/${number}/"
    return publisher.linkedCheck(row, selection[3], url, number, true)
}

def dispatch(List extra, List selection = null, String number = '', String outcome = '') {
    long requested = System.currentTimeMillis()
    node(env.TGOSKITS_WEBHOOK_AGENT) {
        long entered = System.currentTimeMillis()
        if (!extra || entered - requested >= 1000L) {
            echo "Webhook executor wait ${entered - requested} ms, elapsed ${entered - currentBuild.startTimeInMillis} ms"
        }
        deleteDir()
        try {
            writeFile file: 'dispatcher.pyz', encoding: 'Base64', text: '@DISPATCH_ZIP@'
            withEnv(extra + ['GITHUB_API_URL=https://api.github.com', 'GITHUB_REPOSITORY=rcore-os/tgoskits',
                     'JENKINS_JOB_URL=https://jenkins.rcoreos.com/job/TGOSKits/job/Common/job/tgoskits-ci/']) {
                withCredentials([
                    usernamePassword(credentialsId: env.TGOSKITS_GITHUB_APP,
                        usernameVariable: 'APP_USER', passwordVariable: 'GITHUB_TOKEN'),
                    usernamePassword(credentialsId: 'tgoskits-webhook-jenkins',
                        usernameVariable: 'JENKINS_USER', passwordVariable: 'JENKINS_API_TOKEN')
                ]) {
                    if (selection && number) {
                        try {
                            def output = renderReplay(selection, number, outcome)
                            if (output) { writeJSON file: 'rendered.json', json: output }
                        } catch (InterruptedException stop) {
                            throw stop
                        } catch (Exception unavailable) {
                            echo 'Replay details unavailable. Publishing the verdict and console link.'
                        }
                    }
                    sh 'python3 -I -B dispatcher.pyz'
                    return fileExists('replay.txt') ? readFile('replay.txt').readLines() : []
                }
            }
        } finally {
            deleteDir()
        }
    }
}

boolean replay = env.HOOK_ACTION in ['requested_action', 'rerequested']
boolean repository = env.HOOK_AFTER || env.HOOK_PR
if (!replay && !repository && !env.HOOK_JOB) {
    // Only a registration build may change job properties. Concurrent deliveries share this job.
    if (env.HOOK_REPO || env.HOOK_ACTION) { return }
    properties([
        buildDiscarder(logRotator(numToKeepStr: '60')),
        pipelineTriggers([[$class: 'GenericTrigger',
            genericVariables: [@HOOK_FIELDS@],
            @HOOK_FILTER@,
            printContributedVariables: false, printPostContent: false, silentResponse: true,
            causeString: 'GitHub $HOOK_ACTION $HOOK_AFTER $HOOK_HEAD $HOOK_RUN $HOOK_CHECK'
        ]])
    ])
    return
}
if (!env.TGOSKITS_WEBHOOK_AGENT || !env.TGOSKITS_GITHUB_APP || !env.JENKINS_APP_SLUG) {
    error 'Missing trusted webhook configuration'
}
if (replay && (!(env.HOOK_REQUEST ==~ /gh-[1-9][0-9]*-[1-9][0-9]*/) || !(env.HOOK_CHECK ==~ /[1-9][0-9]*/))) {
    echo 'Ignoring unrelated Check'
    return
}
String resource
if (replay) {
    resource = 'github-replay-' + env.HOOK_REQUEST.split('-')[1]
} else if (repository) {
    // Serialize only matching revisions. A new head must not wait behind the old one.
    String head = env.HOOK_PR ? env.HOOK_HEAD : env.HOOK_AFTER
    if (!(head ==~ /[0-9a-f]{40}/)) { error 'Invalid repository revision' }
    resource = 'github-commit-' + head
} else {
    if (![env.HOOK_RUN, env.HOOK_ATTEMPT, env.HOOK_JOB].every { it ==~ /[1-9][0-9]*/ }) {
        error 'Invalid manual workflow identity'
    }
    resource = 'github-' + env.HOOK_RUN
}
if (!replay || env.HOOK_CHECK_NAME == 'Jenkins / CI') {
    timeout(time: 25, unit: 'MINUTES') {
        lock(resource: resource) {
            def pending = dispatch([])
            // Only workflow_dispatch may need to wait for manual input metadata.
            def probes = ['PROBE_MODE': 0, 'PROBE_INPUTS': 0, 'PROBE_CHECKS': 0, 'PROBE_DRAIN': 0]
            while (pending.size() == 1 && (pending[0] == 'wait' || probes.containsKey(pending[0]))) {
                if (pending[0] != 'wait') { probes[pending[0]] += 1 }
                sleep time: 5, unit: 'SECONDS'
                pending = dispatch(probes.collect { key, count -> "${key}=${count}" })
            }
            while (pending) {
                if (pending.size() != 1 || !(pending[0] ==~ /[A-Za-z0-9+\/]+=*/)) {
                    error 'Invalid webhook continuation'
                }
                def probe = ["HANDOFF_STATE=" + pending[0]]
                try {
                    sleep time: 5, unit: 'SECONDS'
                    pending = dispatch(probe)
                } catch (InterruptedException stop) {
                    try {
                        timeout(time: 1, unit: 'MINUTES') { dispatch(probe + ['HANDOFF_CANCEL=true']) }
                    } finally {
                        throw stop
                    }
                }
            }
        }
    }
    return
}
// Serialize updates to the same aggregate without reserving an agent while waiting.
lock(resource: resource) {
    String outcome = 'FAILURE'
    String number = ''
    def args
    boolean finalizeReplay = true
    try {
        args = timeout(time: 5, unit: 'MINUTES') {
            def selection = dispatch(['REPLAY_MODE=prepare'])
            while (selection == ['wait']) {
                sleep time: 5, unit: 'SECONDS'
                selection = dispatch(['REPLAY_MODE=prepare'])
            }
            return selection
        }
        if (!args) {
            finalizeReplay = false
            return
        }
        timeout(time: 165, unit: 'MINUTES') {
            def child = build job: '/' + args[0], waitForStart: true, propagate: false, quietPeriod: 0,
                parameters: [string(name: 'PARENT_BUILD', value: args[1]), string(name: 'CHECK_ID', value: args[2])]
            number = child.number.toString()
            parallel result: {
                outcome = waitForBuild(runId: child.externalizableId, propagate: false, propagateAbort: true).result
            }, link: {
                try {
                    timeout(time: 1, unit: 'MINUTES') {
                        retry(3) { dispatch(['REPLAY_MODE=started', 'REPLAY_BUILD=' + number]) }
                    }
                } catch (Exception unavailable) {
                    echo 'Live console link unavailable. The final report will include it.'
                }
            }
        }
    } catch (InterruptedException stop) {
        outcome = 'ABORTED'
        throw stop
    } finally {
        if (finalizeReplay) {
            timeout(time: 5, unit: 'MINUTES') {
                retry(3) { dispatch(['REPLAY_MODE=finish', 'REPLAY_RESULT=' + outcome, 'REPLAY_BUILD=' + number], args, number, outcome) }
            }
        }
    }
    currentBuild.result = outcome
}
