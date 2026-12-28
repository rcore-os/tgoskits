// Keep the timer independent of long-running downstream builds.
boolean poll = env.JOB_BASE_NAME == 'tgoskits-atomgit-poll'
if (!poll && env.JOB_BASE_NAME != 'tgoskits-atomgit-dispatch') { error 'Unknown AtomGit job' }
boolean enabled = env.TGOSKITS_ATOMGIT_POLL == 'true'
boolean register = !params.containsKey('CI_REF') || params.CI_REF == 'register:'
properties([
    parameters([string(name: 'CI_REF', defaultValue: '', description: 'Polled revision')]),
    pipelineTriggers(poll && enabled ? [cron('TZ=Asia/Shanghai\nH/2 * * * *')] : []),
    disableConcurrentBuilds(abortPrevious: !poll),
    buildDiscarder(logRotator(daysToKeepStr: '14', numToKeepStr: '30', artifactNumToKeepStr: '10'))
])
if (register || !enabled) {
    currentBuild.result = 'NOT_BUILT'
    return
}

String branch = scm.branches[0].name.replaceFirst('^(?:[*]|refs/heads|refs/remotes/origin|origin)/', '')
if (!branch) { error 'Missing AtomGit branch' }
String previous = currentBuild.previousSuccessfulBuild?.description ?: ''
if (!(previous ==~ /[0-9a-f]{40}/)) { previous = '' }
if (poll) {
    String agentPool = 'linux && (qcls1-01 || qcls1-02 || qcls1-03 || qcls1-04 || qcls2-01 || qcls2-02 || qcls2-03 || qcls2-04)'
    String sha
    def dispatch
    timeout(time: 2, unit: 'MINUTES') {
        node(agentPool) {
            withEnv(["GIT_CI_BRANCH=${branch}", 'GIT_TERMINAL_PROMPT=0']) {
                sha = sh(returnStdout: true, script: '''#!/usr/bin/env bash
set -euo pipefail
ref=refs/heads/$GIT_CI_BRANCH
git check-ref-format "$ref"
line=$(git ls-remote --exit-code --refs https://gitcode.com/rcore-os/tgoskits.git "$ref")
[[ $line =~ ^[0-9a-f]{40}[[:blank:]]"$ref"$ ]] || exit 1
echo "${line:0:40}"
''').trim()
            }
        }
        if (sha != previous) {
            dispatch = build job: 'tgoskits-atomgit-dispatch', waitForStart: true, propagate: false,
                             quietPeriod: 0, parameters: [string(name: 'CI_REF', value: sha)]
        }
    }
    if (dispatch) {
        // Dispatch can start even when the controller is disabled or rejected.
        timeout(time: 3, unit: 'MINUTES') {
            while (!dispatch.description && !dispatch.result) { sleep 2 }
            if (dispatch.description != "started:${sha}" && dispatch.description != sha) {
                error 'AtomGit CI start not confirmed'
            }
        }
    }
    currentBuild.description = sha
    return
}

String sha = params.CI_REF
if (!(sha ==~ /[0-9a-f]{40}/)) { error 'Expected a full AtomGit SHA' }
def ci = timeout(time: 2, unit: 'MINUTES') {
    build job: '/TGOSKits/Common/tgoskits-ci', waitForStart: true, propagate: false, quietPeriod: 0,
        parameters: [string(name: 'CI_SOURCE', value: 'atomgit'),
                     string(name: 'CI_REF', value: "ci:${sha}:atomgit-${env.BUILD_NUMBER}:push:${previous}::refs/heads/${branch}")]
}
// Poll acknowledges started builds. Only successful dispatches become diff bases.
currentBuild.description = "started:${sha}"
def finished = waitForBuild runId: ci.externalizableId, propagate: false, propagateAbort: true
currentBuild.result = finished.result
if (finished.result == 'SUCCESS') { currentBuild.description = sha }
