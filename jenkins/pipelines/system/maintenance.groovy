// Probe every agent. Update shared storage only once per Docker host.
def triggers = []
if (env.TGOSKITS_SCHEDULES == 'true') {
    triggers << cron("TZ=Asia/Shanghai\n0 10 * * *")
}
properties([disableConcurrentBuilds(), pipelineTriggers(triggers),
            copyArtifactPermission('../Common/tgoskits-ci'),
            buildDiscarder(logRotator(daysToKeepStr: '14', numToKeepStr: '30', artifactNumToKeepStr: '10'))])

// Audit containers never mount the workspace.
def auditNode(String label, Closure body) {
    node(label) {
        sh '''#!/usr/bin/env bash
set -euo pipefail
work=$(pwd -P)
test "$work" != /
test "$work" = "$(realpath "$WORKSPACE")"
cache=$(realpath -m "${TGOSKITS_CACHE_DIR:-$HOME/.cache/tgoskits-jenkins}")
case "$cache/" in "$work/"*) echo "Cache inside workspace" >&2; exit 1 ;; esac
'''
        deleteDir()
        try {
            body()
        } finally {
            deleteDir()
        }
    }
}

def checkLeases(boolean expire) {
    String auditDir = pwd()
    String auditWorkspace = env.WORKSPACE
    String pending = sh(returnStdout: true, script: 'python3 scripts/jenkins/runtime/resources.py list')
    for (String row : pending.readLines()) {
        def parts = row.split('\t', 2)
        String key = parts[0]
        String work = parts[1]
        if (work == 'INVALID') {
            unstable("Invalid workspace lease on ${env.NODE_NAME}: ${key}")
            continue
        }
        echo "Old workspace lease on ${env.NODE_NAME}: ${work}"
        if (!expire) { continue }
        // ws may allocate an alternate when the requested workspace is held.
        ws(work) {
            if (pwd() == work) {
                dir(auditDir) {
                    withEnv(["LEASE_KEY=${key}", "LEASE_PATH=${work}", "LEASE_AUDIT=${auditWorkspace}"]) {
                        if (sh(returnStatus: true, script: 'python3 scripts/jenkins/runtime/resources.py release') != 0) {
                            unstable("Workspace recovery deferred: ${work}")
                        }
                    }
                }
            } else {
                echo "Workspace still leased: ${work}"
            }
        }
    }
}

def audit(String label, boolean expire, List pool = []) {
    return {
        String name
        int gc = 0
        String signature
        boolean primary = !pool.isEmpty()
        timeout(time: 10, unit: 'MINUTES') {
            auditNode(label) {
                name = env.NODE_NAME
                if (primary ? !pool.contains(name) : name != label) {
                    error "Unexpected maintenance node: ${name}"
                }
                stage(name) {
                    dir('node-audit') {
                        unstash 'audit'
                        checkLeases(expire)
                        if (primary) {
                            int warm = sh(returnStatus: true, script: 'python3 scripts/jenkins/runtime/git_reference.py warm')
                            if (warm != 0) {
                                unstable("Git warmup failed on ${name}")
                            } else if (expire) {
                                gc = sh(returnStatus: true, script: 'python3 scripts/jenkins/runtime/git_reference.py maintain')
                            }
                            int caches = sh(returnStatus: true, script: "python3 scripts/jenkins/runtime/resources.py maintain ${expire ? '--delete-expired' : ''}")
                            if (caches != 0) {
                                unstable("Cache maintenance incomplete on ${name}. Check the Cargo and build input logs.")
                            }
                        }
                        int status = sh(returnStatus: true, script: "python3 scripts/jenkins/runtime/health.py ${primary ? '--host' : ''}")
                        archiveArtifacts artifacts: "health-${name}.json"
                        if (status != 0) { unstable("Check health report for ${name}") }
                        signature = readFile('agent-inputs.json').trim()
                        if (primary) { sh 'docker system df' }
                    }
                }
            }
        }
        return [name: name, signature: signature, gc: gc]
    }
}

def retryMaintenance(String label, List pool) {
    // Release the executor during backoff. Retry only this host's Git GC.
    int gc = 75
    for (int attempt = 1; gc == 75 && attempt <= 2; attempt++) {
        echo "Git cache busy on ${label}. Retry ${attempt}/2 in 30 minutes."
        sleep(time: 30, unit: 'MINUTES')
        timeout(time: 10, unit: 'MINUTES') {
            auditNode(label) {
                if (!pool.contains(env.NODE_NAME)) { error "Unexpected maintenance node: ${env.NODE_NAME}" }
                unstash 'audit'
                gc = sh(returnStatus: true, script: 'python3 scripts/jenkins/runtime/git_reference.py maintain')
            }
        }
    }
    if (gc != 0) { unstable("Git maintenance on ${label} exited with ${gc}") }
}

def auditHost(String host, boolean expire) {
    return {
        def pool = ['01', '02', '03', '04'].collect { host + '-' + it }
        String label = 'linux && (' + pool.join(' || ') + ')'
        // Let Jenkins allocate one available agent. Only the original node
        // can claim its own old workspaces, including on the other three agents.
        def first = audit(label, expire, pool)()
        echo "Host maintenance on ${host}: ${first.name}"
        def peers = [:]
        for (String name : pool) {
            if (name != first.name) { peers[name] = audit(name, expire) }
        }
        if (first.gc == 75) {
            peers['Retry Git GC'] = { retryMaintenance(label, pool) }
        } else if (first.gc != 0) {
            unstable("Git maintenance on ${first.name} exited with ${first.gc}")
        }
        def results = parallel(peers)
        for (String name : pool) {
            if (name != first.name && results[name].signature != first.signature) {
                unstable("Docker images differ on ${name} and ${first.name}.")
            }
        }
        return first.signature
    }
}

// Never borrow from the caches under audit or seed them from a shallow snapshot.
def fetchAuditFiles() {
    def shared = ['scripts/jenkins/**/*.py', 'drivers/net/aic8800/firmware.sha256', 'virtualization/axvm/tests/guests/virq/inputs.toml']
    def files = shared + ['jenkins/checks/**/*.toml', 'test-suit/**/board-*.toml']
    def control = ['jenkins/pipelines/**/*.groovy', 'scripts/test/ci_impact.py', 'scripts/test/ci_suite.py']
    withEnv(["AUDIT_BRANCH=${scm.branches[0].name}", "AUDIT_PATHS=${(files + control).join('\n')}",
             "GIT_CI_URL=${scm.userRemoteConfigs[0].url}", 'GIT_TERMINAL_PROMPT=0']) {
        sh '''#!/usr/bin/env bash
set -euo pipefail
case "$AUDIT_BRANCH" in
    refs/heads/*) branch=${AUDIT_BRANCH#refs/heads/} ;;
    refs/remotes/origin/*) branch=${AUDIT_BRANCH#refs/remotes/origin/} ;;
    '*/'*|origin/*) branch=${AUDIT_BRANCH#*/} ;;
    *) branch=$AUDIT_BRANCH ;;
esac
git check-ref-format "refs/heads/$branch"
git init -q
git remote add -t "$branch" origin "$GIT_CI_URL"
git config --local http.lowSpeedLimit 1024
git config --local http.lowSpeedTime 60
git sparse-checkout set --no-cone --stdin <<< "$AUDIT_PATHS"
git fetch --depth=1 --no-tags --filter=blob:none origin
git checkout --quiet --detach "refs/remotes/origin/$branch"
printf '%s\\n' "$GIT_CI_URL" "$AUDIT_BRANCH" "$(git rev-parse HEAD)" | sha256sum > audit-key
echo "tgoskits-maintenance-$BUILD_NUMBER" > audit-run
date +%s > audit-time
'''
    }
    String revision = sh(script: 'git rev-parse HEAD', returnStdout: true).trim()
    echo "Audit revision: ${revision}"
    stash name: 'audit', includes: files.join(',')
    archiveArtifacts artifacts: (control + shared + ['audit-key', 'audit-run', 'audit-time']).join(','),
                     followSymlinks: false
    return revision
}

boolean expire = env.TGOSKITS_SCHEDULES == 'true' &&
    !currentBuild.getBuildCauses('hudson.triggers.TimerTrigger$TimerTriggerCause').isEmpty()
String sha
String run = "GIT_CI_RUN=tgoskits-maintenance-${env.BUILD_NUMBER}"
timeout(time: 10, unit: 'MINUTES') {
    stage('Fetch audit files') {
        retry(2) {
            auditNode('linux') { sha = fetchAuditFiles() }
        }
    }
}
withEnv([run, "AUDIT_SHA=${sha}", "GIT_CI_URL=${scm.userRemoteConfigs[0].url}"]) {
    def signatures = parallel(qcls1: auditHost('qcls1', expire), qcls2: auditHost('qcls2', expire))
    if (signatures.qcls1 != signatures.qcls2) {
        unstable('Docker images differ between qcls1 and qcls2. Compare their health reports.')
    }
}
