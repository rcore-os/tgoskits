// Probe every agent. Update shared storage only once per Docker host.
// Bootstrap before layout.py is available. Verified against the deployment inventory.
String agentPool = 'linux && (qcls1-01 || qcls1-02 || qcls1-03 || qcls1-04 || qcls2-01 || qcls2-02 || qcls2-03 || qcls2-04)'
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
        boolean completed = false
        try {
            body()
            completed = true
        } finally {
            try {
                deleteDir()
            } catch (InterruptedException stop) {
                throw stop
            } catch (Exception failure) {
                if (completed) { throw failure }
                echo 'Workspace cleanup also failed. Preserving the original interruption or failure.'
            }
        }
    }
}

def checkLeases(boolean expire) {
    boolean busy = false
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
                        int status = sh(returnStatus: true, script: 'python3 scripts/jenkins/runtime/resources.py release')
                        if (status == 75) {
                            busy = true
                        } else if (status != 0) {
                            unstable("Workspace recovery deferred: ${work}")
                        }
                    }
                }
            } else {
                echo "Workspace still leased: ${work}"
            }
        }
    }
    return busy
}

// Leave the executor and workspace before waiting. Only a transient lock
// conflict returns null. Exceptions and cancellations propagate immediately.
def onAgent(String agent, String phase, int delaySeconds, Closure action) {
    return {
        def result = null
        for (int attempt = 0; attempt <= 2 && result == null; attempt++) {
            if (attempt > 0) {
                echo "Git cache busy on ${agent}. Retry ${phase} ${attempt}/2 in ${delaySeconds} seconds."
                sleep(time: delaySeconds, unit: 'SECONDS')
            }
            timeout(time: 10, unit: 'MINUTES') {
                auditNode("linux && ${agent}") {
                    if (env.NODE_NAME != agent) { error "Unexpected maintenance node: ${env.NODE_NAME}" }
                    stage("${agent} ${phase}" + (attempt ? " retry ${attempt}" : '')) {
                        dir('node-audit') {
                            unstash 'audit'
                            result = action(attempt)
                        }
                    }
                }
            }
        }
        return result
    }
}

// Jenkins retry propagates user aborts but handles a step's own timeout.
// Its second invocation records the unavailable node without repeating work.
def isolateNode(String agent, Closure action) {
    return {
        boolean started = false
        def result = null
        retry(2) {
            if (started) {
                unstable("Maintenance unavailable on ${agent}")
            } else {
                started = true
                result = action()
            }
        }
        return result
    }
}

def recoverWorkspaces(String agent) {
    def recover = onAgent(agent, 'workspaces', 30) { attempt ->
        if (checkLeases(true)) {
            if (attempt < 2) { return null }
            unstable("Workspace recovery still busy on ${agent}")
        }
        return true
    }
    return isolateNode(agent, recover)
}

def audit(String agent, boolean expire, Map host) {
    def inspect = onAgent(agent, 'audit', 1800) { attempt ->
        if (!expire) { checkLeases(false) }
        // No Pipeline step between testing and claiming ownership.
        if (host.owner == null) { host.owner = agent }
        if (host.owner != agent) {
            probeHealth(agent, '')
            return publishHealth(agent)
        }

        int status = sh(returnStatus: true, script: "python3 scripts/jenkins/cache/git_reference.py warm ${expire ? '--maintain' : ''}")
        boolean busy = expire && status == 75
        if (attempt == 0) {
            int caches = sh(returnStatus: true, script: "python3 scripts/jenkins/runtime/resources.py maintain ${expire ? '--delete-expired' : ''}")
            if (caches != 0) { unstable("Cache maintenance incomplete on ${agent}. Check the Cargo and build input logs.") }
            if (busy) {
                probeHealth(agent, '--host --defer-git')
                // Keep the partial report even if this agent goes offline during backoff.
                sh 'mkdir -p pending && cp "health-$NODE_NAME.json" pending/'
                archiveArtifacts artifacts: "pending/health-${agent}.json"
                stash name: "probes-${agent}", includes: "health-${agent}.json,agent-inputs.json,nix-image,docker-daemon"
                return null
            }
        }
        if (busy && attempt < 2) { return null }
        if (status != 0) { unstable("Git maintenance on ${agent} exited with ${status}") }
        if (attempt > 0) { unstash "probes-${agent}" }
        if (!busy) { probeHealth(agent, attempt == 0 ? '--host' : '--finish-git') }
        return publishHealth(agent)
    }
    return expire ? isolateNode(agent, inspect) : inspect
}

def probeHealth(String name, String options) {
    int status = sh(returnStatus: true, script: "python3 scripts/jenkins/runtime/health.py ${options}")
    if (status != 0) { unstable("Check health report for ${name}") }
}

def publishHealth(String name) {
    archiveArtifacts artifacts: "health-${name}.json"
    return [name: name, signature: readFile('agent-inputs.json').trim(),
            nix: readFile('nix-image').trim(), daemon: readFile('docker-daemon').trim()]
}

def compareImages(Map left, Map right) {
    if (left.signature != right.signature) {
        unstable("Required Docker image references or IDs differ on ${left.name} and ${right.name}.")
    }
    if (left.nix != right.nix) {
        echo "WARNING: NixOS images differ on ${left.name} and ${right.name}. Check health reports."
    }
}

def auditHost(String host, List pool, boolean expire) {
    return {
        // Finish each node's own releases before this host acquires the Git lock.
        def available = pool
        if (expire) {
            def recoveries = [:]
            for (String name : pool) { recoveries[name] = recoverWorkspaces(name) }
            def recovered = parallel(recoveries)
            available = []
            for (String name : pool) {
                if (recovered[name] == true) { available << name }
            }
            if (!available) { error "No maintenance node available on ${host}" }
        }
        // Finish both image updates before any peer records a local image ID.
        def state = [owner: null, imageIssue: 'Docker image preparation did not complete']
        def prepare = isolateNode(host) {
            // Allow five minutes beyond the shared 60-minute pull deadline for setup and probes.
            timeout(time: 65, unit: 'MINUTES') {
                auditNode("linux && (${available.join(' || ')})") {
                    if (!available.contains(env.NODE_NAME)) { error "Unexpected image host: ${env.NODE_NAME}" }
                    stage("${host} Docker images") {
                        unstash 'audit'
                        def refresh = "python3 scripts/jenkins/runtime/docker_images.py refresh --host ${host} ${expire ? '--delete-expired' : ''}"
                        if (sh(returnStatus: true, script: "${refresh} > docker-refresh-issues") == 0) {
                            state.imageIssue = ''
                            archiveArtifacts artifacts: "starry-ready-${host}.json", followSymlinks: false
                        } else {
                            state.imageIssue = readFile('docker-refresh-issues').trim() ?: 'Docker image refresh failed'
                            unstable("Docker refresh incomplete on ${host}: ${state.imageIssue}")
                        }
                    }
                }
            }
        }
        prepare()
        def peers = [:]
        for (String name : available) {
            peers[name] = audit(name, expire, state)
        }
        def results = withEnv(["AUDIT_DOCKER_ISSUE=${state.imageIssue}"]) { parallel(peers) }
        if (!state.owner || !results[state.owner]) { error "Host maintenance unavailable on ${host}" }
        def first = results[state.owner]
        echo "Host maintenance on ${host}: ${first.name}"
        for (String name : available) {
            if (name == first.name || !results[name]) { continue }
            if (results[name].daemon != first.daemon) {
                unstable("Docker daemons differ on ${name} and ${first.name}.")
            }
            compareImages(first, results[name])
        }
        return first
    }
}

// Never borrow from the caches under audit or seed them from a shallow snapshot.
def fetchAuditFiles(boolean expire) {
    def shared = ['scripts/jenkins/**/*.py', 'drivers/net/aic8800/firmware.sha256', 'components/virtualization/axvm/tests/guests/virq/inputs.toml',
                  'tools/ci/ci_images.py', 'tools/containers/**', 'rust-toolchain.toml', 'apps/starry/hdl-lang/setup-hdl-toolchain.sh']
    def files = shared + ['scripts/jenkins/checks/**/*.toml', 'tests/system/**/board-*.toml']
    def control = ['scripts/jenkins/pipelines/**/*.groovy', 'tools/ci/ci_impact.py', 'tools/ci/ci_suite.py', 'tools/ci/ci_suite_paths.py']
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
    writeFile file: 'cache-generation-ms', text: currentBuild.startTimeInMillis.toString()
    sh "python3 scripts/jenkins/runtime/docker_images.py resolve ${expire ? '--prewarm' : ''}"
    stash name: 'audit', includes: (files + ['cache-generation-ms', 'docker-refs.json']).join(',')
    archiveArtifacts artifacts: (control + shared + ['audit-key', 'audit-run', 'audit-time', 'cache-generation-ms', 'docker-refs.json']).join(','),
                     followSymlinks: false
    return revision
}

boolean expire = env.TGOSKITS_SCHEDULES == 'true' &&
    !currentBuild.getBuildCauses('hudson.triggers.TimerTrigger$TimerTriggerCause').isEmpty()
String sha
String layout
String run = "GIT_CI_RUN=tgoskits-maintenance-${env.BUILD_NUMBER}"
timeout(time: 10, unit: 'MINUTES') {
    stage('Fetch audit files') {
        retry(2) {
            auditNode(agentPool) {
                sha = fetchAuditFiles(expire)
                layout = sh(returnStdout: true, script: 'python3 scripts/jenkins/planning/layout.py')
                if (!layout.trim()) { error 'No maintenance hosts configured' }
            }
        }
    }
}
withEnv([run, "AUDIT_SHA=${sha}", "GIT_CI_URL=${scm.userRemoteConfigs[0].url}"]) {
    def hosts = [:]
    for (String line : layout.readLines()) {
        def fields = line.tokenize(' ')
        hosts[fields[0]] = auditHost(fields[0], fields.tail(), expire)
    }
    def results = parallel(hosts)
    def first = null
    def owners = [:]
    for (String host : hosts.keySet()) {
        String daemon = results[host].daemon
        if (daemon) {
            if (owners.containsKey(daemon)) {
                unstable("Hosts ${owners[daemon]} and ${host} share a Docker daemon.")
            }
            owners[daemon] = host
        }
        if (first == null) { first = results[host] }
        else { compareImages(first, results[host]) }
    }
}
