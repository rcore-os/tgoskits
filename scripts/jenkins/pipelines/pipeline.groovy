// All test jobs load this script through the trusted sandbox bootstrap.
if (env.TG_BOOTSTRAP_LOAD != 'true') { error 'Deploy the Jenkins sandbox bootstrap before running tests' }
return this

// Run only while Jenkins holds the node's exclusive workspace lease.
def cleanWorkspaceFiles() {
    sh '''#!/usr/bin/env bash
set -euo pipefail
work=$(pwd -P)
test "$work" != /
test "$work" = "$(realpath "$WORKSPACE")"
cache=$(realpath -m "${TGOSKITS_CACHE_DIR:-$HOME/.cache/tgoskits-jenkins}")
case "$cache/" in "$work/"*) echo "Cache inside workspace" >&2; exit 1 ;; esac
# Standard containers mount at the host path. NixOS mounts at /workspace.
active=$(docker ps -aq --filter "volume=$work")
nix=$(docker ps -aq --filter "label=org.tgoskits.jenkins.workspace=$work")
if [[ -n "$active$nix" ]]; then
    echo "Workspace is still mounted by Docker. Skipping cleanup." >&2
    exit 1
fi
'''
    deleteDir()
    referenceLease('release')
}

// A finalizer is required on success. On failure, keep the original exception
// (including Jenkins timeout and cancellation metadata) and log the secondary error.
def finishStep(boolean completed, String label, Map row = null, Closure action) {
    try {
        action()
    } catch (Exception failure) {
        if (completed) {
            if (row != null && !(failure instanceof InterruptedException)) {
                row.note = label + ' failed'
            }
            throw failure
        }
        echo "WARNING: ${label} also failed. Preserving the original failure."
    }
}

// Leave one of the four executors on the first shared agent for short control steps.
// Release it before joining the other agents' queue. Never retry a started check.
def withCheckNode(String label, boolean check, Closure work) {
    String alternate = ''
    node(label) {
        String dispatcher = env.TGOSKITS_WEBHOOK_AGENT?.trim()
        if (check && dispatcher && env.EXECUTOR_NUMBER == '3') {
            def shared = nodesByLabel(label: "(${label}) && (${dispatcher})")
            if (shared && shared.sort()[0] == env.NODE_NAME) {
                String rest = "(${label}) && !${env.NODE_NAME}"
                if (nodesByLabel(label: rest)) { alternate = rest }
            }
        }
        if (!alternate) { work() }
    }
    if (alternate) { node(alternate) { work() } }
}

def temporaryNode(String label, Map row = null, Closure body) {
    long requested = System.currentTimeMillis()
    withCheckNode(label, row != null) {
        long queued = System.currentTimeMillis() - requested
        cleanWorkspaceFiles()
        String control = "${pwd(tmp: true)}/tgoskits-control"
        withEnv(["CONTROL_DIR=${control}", "CI_QUEUE_MS=${queued}"]) {
            dir(control) { deleteDir() }
            boolean interrupted = false
            boolean completed = false
            try {
                referenceLease('start')
                body()
                completed = true
            } catch (InterruptedException stop) {
                interrupted = true
                throw stop
            } finally {
                boolean cleaned = false
                try {
                    finishStep(completed, 'Workspace cleanup', row) {
                        if (cleanWorkspaceFiles() == 'repair' && !interrupted) { recoverGitCache() }
                    }
                    cleaned = true
                } finally {
                    finishStep(completed && cleaned, 'Control directory cleanup', row) {
                        dir(control) { deleteDir() }
                    }
                }
            }
        }
    }
}

// Before the first checkout the Python helper is not available on this node.
// Use the same lock and workspace key as git_reference.py.
def referenceLease(String action) {
    withEnv(["GIT_LEASE_ACTION=${action}"]) {
        return sh(returnStdout: true, script: '''#!/usr/bin/env bash
set -eu
base=${TGOSKITS_CACHE_DIR:-"$HOME/.cache/tgoskits-jenkins"}
[[ "$base" = /* ]] || exit 0
base=$(realpath -m "$base")
root="$base/git"
repo="$root/tgoskits.git"
key=$(printf %s "$(pwd -P)" | sha256sum)
key=${key%% *}
leases="$base/workspaces"
[[ ! -L "$leases" ]] || exit 1
if [[ "$GIT_LEASE_ACTION" = start ]]; then
    umask 077
    mkdir -p "$leases"
    tmp=$(mktemp "$leases/.lease.XXXXXXXX")
    printf '%s\n' "$NODE_NAME" "$BUILD_TAG" "$(pwd -P)" > "$tmp"
    mv -T "$tmp" "$leases/$key"
    exit 0
fi
if [[ ! -d "$repo/objects" ]]; then
    if [[ "$GIT_LEASE_ACTION" = release && ! -e "$repo" ]]; then rm -f -- "$leases/$key"; fi
    exit 0
fi
[[ ! -L "$root" && ! -L "$repo" && ! -L "$repo/objects" ]] || exit 0
[[ ! -e "$repo/objects/info/alternates" && ! -L "$root/tgoskits.lock" ]] || exit 0
[[ ! -L "$repo/config" && ! -L "$repo/refs" && ! -L "$repo/refs/jenkins" ]] || exit 0
ref="refs/jenkins/active/$key"
exec 9>>"$root/tgoskits.lock" || exit 0
flock -w 480 9 || { echo "Git cache lock unavailable" >&2; exit 0; }
[[ "$(git --git-dir="$repo" rev-parse --is-bare-repository)" = true ]] || exit 0
[[ "$(git --git-dir="$repo" config --local --no-includes --get tgoskits.cacheVersion)" = 2 ]] || exit 0
if [[ "$GIT_LEASE_ACTION" = reserve ]]; then
    [[ ! -e "$repo/tgoskits-repair" && ! -L "$repo/tgoskits-repair" ]] || exit 0
    git --git-dir="$repo" update-ref --no-deref "$ref" HEAD && printf '%s' "$repo" || true
else
    git --git-dir="$repo" update-ref --no-deref -d "$ref" || { echo "Check Git lease $ref" >&2; exit 0; }
    rm -f -- "$leases/$key"
    if [[ -f "$repo/tgoskits-repair" && -z "$(git --git-dir="$repo" for-each-ref --count=1 refs/jenkins/active)" ]]; then
        printf repair
    fi
fi
''').trim()
    }
}

def checkoutOnce(String sha, String reference) {
    checkout scmGit(branches: [[name: sha]],
                    userRemoteConfigs: [[url: env.GIT_CI_URL]],
                    extensions: [cloneOption(reference: reference, shallow: false, noTags: false)])
}

// Retry a failed transport before releasing the reference lease. A cancelled
// checkout must escape both this retry and the independent cache fallback.
def scmCheckout(String sha, String reference, boolean retryAllowed = true) {
    try {
        checkoutOnce(sha, reference)
    } catch (InterruptedException stop) {
        throw stop
    } catch (Exception failure) {
        if (!retryAllowed) { throw failure }
        echo 'SCM checkout failed. Retrying with HTTP/1.1 and the same Git reference settings.'
        sleep time: 5, unit: 'SECONDS'
        int slot = (env.GIT_CONFIG_COUNT ?: '0').toInteger()
        withEnv(["GIT_CONFIG_COUNT=${slot + 1}", "GIT_CONFIG_KEY_${slot}=http.version",
                 "GIT_CONFIG_VALUE_${slot}=HTTP/1.1"]) {
            checkoutOnce(sha, reference)
        }
    }
}

def checkedHead(String expected) {
    String actual = sh(script: 'git rev-parse HEAD', returnStdout: true).trim()
    if (expected && actual != expected) { error "Wrong checkout: ${actual} (expected ${expected})" }
    if (env.CI_SOURCE == 'atomgit') {
        sh 'git merge-base --is-ancestor HEAD "refs/remotes/origin/$GIT_CI_BRANCH"'
    }
    return actual
}

// Mainline image publication runs independently of the repository webhook.
// Keep parent and child jobs on the same control snapshot, including PR base scripts.
def controlFiles() {
    return 'scripts/jenkins/pipelines/**/*.groovy,scripts/jenkins/**/*.py,tools/ci/ci_impact.py,tools/ci/ci_suite.py,tools/ci/ci_suite_paths.py,tools/ci/ci_images.py,tools/containers/**,rust-toolchain.toml,apps/starry/hdl-lang/setup-hdl-toolchain.sh,drivers/net/aic8800/firmware.sha256,components/virtualization/axvm/tests/guests/virq/inputs.toml,audit-run,cache-generation-ms,ci-source,ci-branch'
}

// A manual deployment may already have verified this exact control revision on both hosts.
def auditedControl(String sha) {
    if (!env.GIT_CI_BRANCH || !sha || sha != env.TG_CONTROL_SHA || env.JOB_BASE_NAME != 'tgoskits-ci' || env.CI_EVENT != 'workflow_dispatch' ||
        env.SINCE_REF) { return false }
    return dir(env.CONTROL_DIR) {
        try {
            copyArtifacts projectName: '/TGOSKits/System/tgoskits-maintenance', selector: specific('lastStableBuild'),
                          filter: controlFiles() + ',audit-key,audit-time', optional: true, fingerprintArtifacts: false
            int status = withEnv(["AUDIT_BRANCH=*/${env.GIT_CI_BRANCH}", "AUDIT_SHA=${sha}"]) {
                sh(returnStatus: true, script: '''#!/usr/bin/env bash
set -euo pipefail
test -f audit-key && test -f audit-run && test -f audit-time || exit 1
grep -qxE 'tgoskits-maintenance-[0-9]+' audit-run
grep -qxE '[0-9]{10}' audit-time
age=$(( $(date +%s) - $(cat audit-time) ))
(( age >= 0 && age < 86400 ))
test -s scripts/jenkins/cache/git_reference.py
test -s scripts/jenkins/pipelines/common/controller.groovy
grep -qF 'def runPipeline()' scripts/jenkins/pipelines/pipeline.groovy
test "$(printf '%s\\n' "$GIT_CI_URL" "$AUDIT_BRANCH" "$AUDIT_SHA" | sha256sum)" = "$(cat audit-key)"
''')
            }
            if (status == 0) {
                echo "Jenkins control revision ${sha} from maintenance"
                return true
            }
        } catch (InterruptedException stop) {
            throw stop
        } catch (Exception unavailable) {
            echo 'Maintenance snapshot unavailable. Using SCM.'
        }
        deleteDir()
        return false
    }
}

def snapshotControl(String revision) {
    if (!(revision ==~ /[0-9a-f]{40}/)) { error 'Invalid Jenkins control revision' }
    echo "Jenkins control revision ${revision}"
    withEnv(["CONTROL_SHA=${revision}"]) {
        sh '''#!/usr/bin/env bash
set -euo pipefail
mkdir -p "$CONTROL_DIR"
files=(scripts/jenkins tools/ci/ci_impact.py tools/ci/ci_suite.py tools/ci/ci_suite_paths.py
       tools/ci/ci_images.py tools/containers rust-toolchain.toml apps/starry/hdl-lang/setup-hdl-toolchain.sh
       drivers/net/aic8800/firmware.sha256 components/virtualization/axvm/tests/guests/virq/inputs.toml)
git --no-replace-objects archive "${CONTROL_SHA}^{commit}" "${files[@]}" |
    tar -x -C "$CONTROL_DIR"
'''
    }
}

def loadControl(String name) {
    dir(env.CONTROL_DIR) { load "scripts/jenkins/pipelines/${name}.groovy" }
}

def recoverGitCache() {
    // Recovery is best-effort. An interrupted build must still stop.
    try {
        if (sh(returnStatus: true, script: 'python3 "$CONTROL_DIR/scripts/jenkins/cache/git_reference.py" repair') != 0) {
            echo 'Git repair deferred. The next checkout or audit will retry.'
        }
    } catch (InterruptedException stop) {
        throw stop
    } catch (Exception unavailable) {
        echo 'Git recovery helper unavailable. The next checkout or audit will retry.'
    }
}

// Keep the reservation while rebuilding the workspace. Never run the test tree's control scripts.
def cachedPlan(String reference, String sha, String controlSha, String helper) {
    try {
        deleteDir()
        dir(env.CONTROL_DIR) { deleteDir() }
        withEnv(["GIT_DIR=${reference}", 'GIT_NO_REPLACE_OBJECTS=1']) {
            sh 'test "$(git rev-parse --verify "$TG_CONTROL_SHA^{commit}")" = "$TG_CONTROL_SHA"'
            snapshotControl(controlSha)
        }
        withEnv(["GIT_CI_SHA=${sha}"]) {
            sh 'python3 "$CONTROL_DIR/scripts/jenkins/runtime/resources.py" plan'
            sh "${helper} checkout --offline"
        }
        checkedHead(sha)
        return true
    } catch (InterruptedException stop) {
        throw stop
    } catch (Exception unavailable) {
        echo 'Pinned cache checkout unavailable.'
        return false
    }
}

// The Git plugin can hide transport details behind a generic retry error.
// Classify only the independent retry, without forwarding stderr to Checks.
def retryController(String sha, Map progress) {
    sleep time: 5, unit: 'SECONDS'
    int status = withEnv(["GIT_CI_SHA=${sha}", 'GIT_TERMINAL_PROMPT=0', 'LC_ALL=C', 'GIT_NO_REPLACE_OBJECTS=1']) {
        sh(returnStatus: true, script: '''#!/usr/bin/env bash
set -euo pipefail
git init -q
git remote add origin "$GIT_CI_URL"
if timeout 600 git -c http.version=HTTP/1.1 fetch --force --tags origin \
    '+refs/heads/*:refs/remotes/origin/*' 2>.git/fetch-error; then
    git checkout -q --detach "$GIT_CI_SHA"
    git diff --quiet HEAD --
else
    code=$?
    cat .git/fetch-error >&2
    grep -qF 'GnuTLS recv error (-110)' .git/fetch-error && exit 20
    if [[ "$code" = 124 ]] || grep -Eq 'curl 28|Connection timed out' .git/fetch-error; then exit 21; fi
    grep -qF 'Could not resolve host' .git/fetch-error && exit 22
    exit 23
fi
''')
    }
    if (status) {
        progress.cause = [20: 'TLS connection interrupted', 21: 'connection timed out',
                          22: 'DNS resolution failed', 23: 'remote fetch failed'][status] ?: 'pinned checkout failed'
        error "Git checkout failed · ${progress.cause}"
    }
}

def checkoutRevision(String sha, boolean planning = false, Map progress = [:]) {
    if (!(sha ==~ /[0-9a-f]{40}/)) { error 'Expected a full commit SHA' }
    String parent = params.PARENT_BUILD ?: ''
    String run = parent ? "tgoskits-ci-${parent}" : "${env.JOB_BASE_NAME}-${env.BUILD_NUMBER}"
    String helper = 'python3 "$CONTROL_DIR/scripts/jenkins/cache/git_reference.py"'
    String fallbackSeed = "${helper} seed --verify-cache"
    withEnv(["GIT_CI_RUN=${run}"]) {
        boolean audited = planning && env.CI_SOURCE == 'github' && auditedControl(sha)
        if (!planning || audited) {
            if (!audited) { dir(env.CONTROL_DIR) { unstash 'control' } }
            String audit = dir(env.CONTROL_DIR) { fileExists('audit-run') ? readFile('audit-run').trim() : '' }
            int status
            withEnv(["GIT_CI_SHA=${sha}", "GIT_CI_AUDIT=${audit}"]) {
                sh 'python3 "$CONTROL_DIR/scripts/jenkins/runtime/resources.py" plan'
                status = sh(returnStatus: true, script: "${helper} checkout")
            }
            if (status == 0) { return checkedHead(sha) }
            echo 'Git cache unavailable. Retrying pinned SCM checkout without the cache.'
            cleanWorkspaceFiles()
            referenceLease('start')
            scmCheckout(sha, '')
            checkedHead(sha)
            sh fallbackSeed
            return sha
        }

        String reference = referenceLease('reserve')
        String actual = sha
        String controlSha = env.TG_CONTROL_SHA
        String seed = "${helper} seed"
        boolean github = env.CI_SOURCE == 'github'
        try {
            scmCheckout(sha, reference, !github)
            actual = checkedHead(sha)
            snapshotControl(controlSha)
        } catch (Exception failure) {
            if (failure instanceof InterruptedException || (!github && !reference)) { throw failure }
            if (github && reference && cachedPlan(reference, sha, controlSha, helper)) { return sha }
            echo 'Git checkout or control snapshot failed. Retrying without the cache.'
            // A broken archive can leave a partial tree outside the workspace.
            dir(env.CONTROL_DIR) { deleteDir() }
            cleanWorkspaceFiles()
            referenceLease('start')
            if (github) { retryController(actual, progress) }
            else { scmCheckout(actual, '', false) }
            actual = checkedHead(actual)
            snapshotControl(controlSha)
            seed = fallbackSeed
        }
        sh 'python3 "$CONTROL_DIR/scripts/jenkins/runtime/resources.py" plan'
        if (sh(returnStatus: true, script: seed) != 0) {
            echo 'Git history validation failed. Retrying the selected SHA without the cache.'
            cleanWorkspaceFiles()
            referenceLease('start')
            scmCheckout(actual, '')
            checkedHead(actual)
            sh fallbackSeed
        }
        return actual
    }
}

// Only optional build inputs may fall back. Never catch a test or a cancellation.
def optionalTransfer(Closure transfer) {
    try {
        transfer()
        return true
    } catch (InterruptedException stop) {
        throw stop
    } catch (Exception unavailable) {
        echo 'Optional CI artifact transfer failed. Using the default build inputs.'
        return false
    }
}

def githubState(String path) {
    String response
    withCredentials([usernamePassword(credentialsId: env.TGOSKITS_GITHUB_APP,
                    usernameVariable: 'CHECKS_USER', passwordVariable: 'CHECKS_TOKEN')]) {
        response = httpRequest(url: "https://api.github.com/repos/rcore-os/tgoskits/${path}",
            httpMode: 'GET', quiet: true, timeout: 10, validResponseCodes: '200',
            customHeaders: [[name: 'Authorization', value: 'Bearer ' + env.CHECKS_TOKEN, maskValue: true]]).content
    }
    return readJSON(text: response, returnPojo: true)
}

// Fetch on the controller. Only the public machine records cross into the workspace.
def retryEvidence(String sha) {
    for (int attempt = 0; attempt < 3; attempt++) {
        if (attempt) { sleep time: 2, unit: 'SECONDS' }
        def records = readRetryEvidence(sha)
        if (records != null) { return records }
    }
    error 'Incomplete or changing retry history'
}

def readRetryEvidence(String sha) {
    if (!env.JENKINS_APP_SLUG) { error 'Missing Jenkins App slug' }
    String prefix = "gh-${env.PLAN_REQUEST.split('-')[1]}-"
    def records = []
    def seen = [] as Set
    int total = -1
    int offset = 0
    while (total < 0 || offset < total) {
        int page = offset / 100 + 1
        def data = githubState("commits/${sha}/check-runs?filter=all&per_page=100&page=${page}")
        if (total < 0) { total = data.total_count }
        int remaining = total - offset
        if (total < 0 || data.total_count != total || data.check_runs.size() != (remaining > 100 ? 100 : remaining)) {
            return null
        }
        for (def row : data.check_runs) {
            if (total > 100 && (row.id == null || !seen.add(row.id))) { return null }
            if (row.app?.slug == env.JENKINS_APP_SLUG && row.head_sha == sha &&
                row.external_id?.startsWith(prefix)) {
                records << [head_sha: sha, external_id: row.external_id, app: [slug: env.JENKINS_APP_SLUG],
                            name: row.name, id: row.id, status: row.status, conclusion: row.conclusion,
                            output: [text: row.output?.text]]
            }
        }
        offset += data.check_runs.size()
    }
    return records
}

// Only a manual dispatch has an Actions run. Never infer cancellation from a missing response.
def workflowCancelled(String sha) {
    String tip
    if (env.CI_EVENT == 'pull_request' && env.TG_PR_NUMBER ==~ /[1-9][0-9]*/) {
        def live = githubState("pulls/${env.TG_PR_NUMBER}")
        if (live.number.toString() != env.TG_PR_NUMBER) { return false }
        if (live.state == 'closed') { return true }
        if (env.TG_PR_TARGET && live.base?.ref && live.base.ref != env.TG_PR_TARGET) { return true }
        tip = live.head?.sha
    } else if (env.CI_EVENT == 'push' && env.GIT_CI_BRANCH in ['jenkins-test', 'feat/ci-jenkins-qemu']) {
        def live = githubState("git/ref/heads/${env.GIT_CI_BRANCH}")
        if (live.ref != "refs/heads/${env.GIT_CI_BRANCH}") { return false }
        tip = live.object?.sha
    } else if (env.CI_EVENT == 'workflow_dispatch') {
        def parts = env.PLAN_REQUEST.split('-')
        def run = githubState("actions/runs/${parts[1]}/attempts/${parts[2]}")
        return run.id.toString() == parts[1] && run.run_attempt.toString() == parts[2] &&
               run.head_sha == sha && run.conclusion == 'cancelled'
    }
    return tip != null && tip ==~ /[0-9a-f]{40}/ && tip != sha
}

// No node is held by either the controller or its cancellation watcher.
def watchWorkflow(String sha, Closure work, Closure heartbeat, Map results, Map progress) {
    def state = [done: false]
    parallel failFast: true, tests: {
        try { work() } finally { state.done = true }
    }, cancellation: {
        long nextUpdate = 0
        boolean announced = false
        boolean planned = false
        while (!state.done) {
            // Use the same publisher for the heartbeat and Preflight confirmation.
            boolean ready = results['tgoskits-preflight']?.result == 'SUCCESS'
            boolean hasPlan = progress.plan != null
            if (System.currentTimeMillis() >= nextUpdate || (ready && !announced) || (hasPlan && !planned)) {
                try {
                    heartbeat()
                    announced = ready
                    planned = hasPlan
                } catch (InterruptedException stop) {
                    throw stop
                } catch (Exception unavailable) {
                    echo 'Cannot refresh GitHub Checks heartbeat'
                }
                nextUpdate = System.currentTimeMillis() + 120000L
            }
            boolean cancelled = false
            try {
                cancelled = workflowCancelled(sha)
            } catch (InterruptedException stop) {
                throw stop
            } catch (Exception unavailable) {
                echo 'Cannot confirm cancellation with GitHub. Keeping the current build.'
            }
            if (cancelled && !state.done) {
                currentBuild.result = 'ABORTED'
                error 'The request was cancelled or the tested revision was superseded'
            }
            for (int i = 0; i < 6 && !state.done; i++) { sleep time: 5, unit: 'SECONDS' }
        }
    }
}

// BUILD_URL can point at a private controller. Only publish managed build paths.
def publicBuildUrl(String project, String number) {
    if (!(project ==~ /TGOSKits\/[A-Za-z]+\/tgoskits-[a-z-]+/) || !(number ==~ /[1-9][0-9]*/)) {
        return ''
    }
    return "https://jenkins.rcoreos.com/job/${project.tokenize('/').join('/job/')}/${number}/"
}

// Reuse the same App, SHA and pagination checks as selective retries.
def failedChecks(String sha, List plan, Map names) {
    def expected = plan.collect { names[it[0]] + ' / ' + it[1] }
    def failures = []
    def cancelled = []
    try {
        for (def run : retryEvidence(sha)) {
            if (run.external_id != env.PLAN_REQUEST || !expected.contains(run.name) ||
                run.status != 'completed' || !(run.id.toString() ==~ /[1-9][0-9]*/)) { continue }
            String link = "[${run.name}](https://github.com/rcore-os/tgoskits/runs/${run.id})"
            if (run.conclusion in ['failure', 'timed_out']) {
                failures << "- ${link} · ${run.conclusion == 'timed_out' ? 'Timed out' : 'Failed'}"
            } else if (run.conclusion == 'cancelled') {
                cancelled << "- ${link}"
            }
        }
    } catch (InterruptedException stop) {
        throw stop
    } catch (Exception unavailable) {
        return ['', 'Check links unavailable. See the pipeline consoles below.']
    }
    def lines = []
    if (failures) { lines += ['', '### Failed checks', ''] + failures }
    if (cancelled) {
        lines += ['', "<details><summary>Cancelled (${cancelled.size()})</summary>", ''] + cancelled + ['', '</details>']
    }
    return lines
}

def controllerOutput(String sha, Map results, Map progress, String conclusion) {
    long seconds = (System.currentTimeMillis() - currentBuild.startTimeInMillis) / 1000
    long minutes = seconds / 60
    def labels = [success: '✅ Passed', failure: '❌ Failed', cancelled: '⚪ Cancelled', timed_out: '⏱️ Timed out']
    String statusLabel = conclusion ? (labels[conclusion] ?: conclusion) : "🔄 ${progress.stage}"
    def lines = ["**${statusLabel}** · ${minutes}m ${seconds % 60}s · `${sha.take(12)}`  "]
    if (progress.cause) { lines << "Git checkout failed · ${progress.cause}" }
    String preflight = results['tgoskits-preflight']?.result
    if (preflight && preflight != 'SUCCESS') {
        lines << 'Downstream checks blocked by Preflight. See the Preflight checks for details.'
    }
    def failedPhases = []
    if (!progress.phases) {
        if (conclusion) { lines << 'Test plan unavailable. Downstream pipelines were not run.' }
    } else {
        def names = [static: 'Preflight', workspace: 'Workspace', arceos: 'ArceOS', starry: 'StarryOS', axvisor: 'AxVisor']
        if (conclusion == 'failure' && progress.plan) {
            lines += failedChecks(sha, progress.plan, names)
        }
        def phases = names.keySet().findAll { progress.phases.contains(it) }
        boolean gated = phases.contains('static') && !preflight
        int finished = phases.count { results['tgoskits-' + names[it].toLowerCase()] != null }
        def counts = ["${finished}/${phases.size()} completed"]
        if (progress.plan) { counts << "${progress.plan.size()} checks planned" }
        int remaining = phases.size() - finished
        if (!conclusion && remaining && (!preflight || preflight == 'SUCCESS')) {
            counts << "${gated ? 1 : remaining} queued or running"
            if (gated && remaining > 1) { counts << "${remaining - 1} waiting" }
        }
        lines += ['', counts.join(' · '), '', '| Pipeline | Checks | Status | Build |', '|---|---:|---|---|']
        def states = [SUCCESS: '✅ Passed', FAILURE: '❌ Failed', ABORTED: '⚪ Cancelled', UNSTABLE: '🟠 Unstable']
        for (String phase : phases) {
            String name = names[phase]
            def child = results['tgoskits-' + name.toLowerCase()]
            if (child && child.result != 'SUCCESS' && !failedPhases.contains(phase)) { failedPhases << phase }
            String status = child ? (states[child.result] ?: child.result) :
                (preflight && preflight != 'SUCCESS' ? 'Blocked' : conclusion ? 'Unconfirmed' :
                 gated && phase != 'static' ? 'Waiting for Preflight' : '🔄 Queued or running')
            def count = progress.plan ? progress.plan.count { it[0] == phase } : '-'
            String url = child ? publicBuildUrl(child.project, child.number.toString()) : ''
            String number = url ? "[#${child.number}](${url}) · [Console Output](${url}console)" : '-'
            lines << "| ${name} | ${count} | ${status} | ${number} |"
        }
    }
    return [summary: lines.join('\n'),
            data: [build: env.BUILD_NUMBER, repository: env.CI_EVENT in ['push', 'pull_request'],
                   repairable: progress.reported == true,
                   failed_phases: failedPhases, retry_of: progress.retryOf, plan: progress.plan,
                   preflight: preflight == 'SUCCESS', heartbeat: System.currentTimeMillis().toString().take(10).toLong()]]
}

// POST has no idempotency key. After an ambiguous response only retry reads.
def recoverCheck(String sha, String name) {
    def records = readRetryEvidence(sha)
    def matches = records?.findAll { it.external_id == env.PLAN_REQUEST && it.name == name }
    if (matches?.size() != 1 || matches[0].status != 'in_progress' ||
        !(matches[0].id.toString() ==~ /[1-9][0-9]*/)) {
        error 'Cannot confirm a unique active GitHub Check'
    }
    return matches[0].id.toString()
}

// The controller owns each Check Run ID. Never infer the repo or SHA from a cached checkout.
def githubCheck(String sha, String name, Map results, String id = '', String conclusion = '') {
    if (!(sha ==~ /[0-9a-f]{40}/) || !(env.PLAN_REQUEST ==~ /gh-[1-9][0-9]*-[1-9][0-9]*/) ||
        env.CI_SOURCE != 'github' || !env.TGOSKITS_GITHUB_APP) {
        error 'Missing GitHub App or invalid Checks context'
    }
    def registration = results.rows ? results.rows[0] : results
    if (!id && registration.creationUncertain) { return recoverCheck(sha, name) }
    String buildUrl = publicBuildUrl(env.JOB_NAME, env.BUILD_NUMBER)
    def payload = id ? [status: 'in_progress'] :
        [name: name, head_sha: sha, external_id: env.PLAN_REQUEST, status: 'in_progress',
         details_url: buildUrl ? buildUrl + 'console' : "https://github.com/rcore-os/tgoskits/commit/${sha}/checks"]
    if (conclusion) {
        payload.status = 'completed'
        payload.conclusion = conclusion
        if (results.rows && buildUrl) {
            payload.actions = [[label: 'Re-run', description: 'Run this check again', identifier: "rerun-${env.BUILD_NUMBER}"]]
        } else if (!results.rows && name == 'Jenkins / CI' && env.CI_EVENT in ['push', 'pull_request']) {
            payload.actions = []
            if (conclusion != 'success' && results.progress.plan) {
                payload.actions << [label: 'Re-run failed jobs', description: 'Retry failed, cancelled and blocked jobs', identifier: "failed-${env.BUILD_NUMBER}"]
            }
            payload.actions << [label: 'Re-run all jobs', description: 'Run the entire plan again', identifier: "all-${env.BUILD_NUMBER}"]
        }
    }
    // Registration can race a fast test. Only a completed PATCH may expose its verdict.
    def output = results.rows ? results.publisher.linkedCheck(id ? registration : [id: registration.id], sha, buildUrl, env.BUILD_NUMBER) :
        controllerOutput(sha, results.children, results.progress, conclusion)
    if (!results.rows && buildUrl) {
        output.summary = "[Console Output](${buildUrl}console) · [Jenkins #${env.BUILD_NUMBER}](${buildUrl})\n\n" + output.summary
    }
    if (payload.actions && !results.rows) {
        output.summary += '\n\n**Check actions** · ' + payload.actions.collect { it.label }.join(' · ')
    } else if (results.rows && conclusion && conclusion != 'success' && env.CI_EVENT in ['push', 'pull_request']) {
        output.summary += "\n\nFor batch retries, open **Jenkins / CI** in [Checks](https://github.com/rcore-os/tgoskits/commit/${sha}/checks) after it finishes."
    }
    String data = writeJSON(returnText: true, json: output.data)
    payload.output = [title: name, summary: output.summary, text: "<!-- tgoskits:v1 ${data} -->"]
    String body = writeJSON(returnText: true, json: payload)
    String endpoint = 'https://api.github.com/repos/rcore-os/tgoskits/check-runs'
    def result
    try {
        withCredentials([usernamePassword(credentialsId: env.TGOSKITS_GITHUB_APP,
                        usernameVariable: 'CHECKS_USER', passwordVariable: 'CHECKS_TOKEN')]) {
            if (!id) { registration.creationUncertain = true }
            def response = httpRequest(url: id ? endpoint + '/' + id : endpoint,
                httpMode: id ? 'PATCH' : 'POST', contentType: 'APPLICATION_JSON',
                requestBody: body, quiet: true, timeout: 20, validResponseCodes: id ? '200' : '201,429',
                customHeaders: [[name: 'Authorization', value: 'Bearer ' + env.CHECKS_TOKEN, maskValue: true]])
            if (response.status == 429) {
                registration.creationUncertain = false
            } else {
                result = readJSON(text: response.content, returnPojo: true)
            }
        }
    } catch (InterruptedException stop) {
        throw stop
    } catch (Exception unavailable) {
        if (id || !registration.creationUncertain) { throw unavailable }
        return recoverCheck(sha, name)
    }
    if (!result) { error 'GitHub Check creation rate limited' }
    if (result.head_sha != sha || result.external_id != env.PLAN_REQUEST || result.name != name ||
        !(result.id.toString() ==~ /[1-9][0-9]*/) || result.status != payload.status ||
        (id && (result.id.toString() != id || (conclusion && result.conclusion != conclusion)))) {
        error 'Unexpected GitHub Checks response'
    }
    registration.creationUncertain = false
    return result.id.toString()
}

def withCheck(String name, String sha, Map details, Closure body) {
    if (!name) { body({}); return }
    String id
    retry(3) {
        if (details.creationUncertain) { sleep time: 2, unit: 'SECONDS' }
        id = githubCheck(sha, name, details)
    }
    String conclusion = 'failure'
    try {
        body { githubCheck(sha, name, details, id) }
        if (currentBuild.currentResult == 'SUCCESS') { conclusion = 'success' }
    } catch (InterruptedException stop) {
        conclusion = 'cancelled'
        throw stop
    } finally {
        if (currentBuild.currentResult == 'ABORTED') { conclusion = 'cancelled' }
        finishStep(conclusion == 'success', "Publish ${name}") {
            retry(3) { githubCheck(sha, name, details, id, conclusion) }
        }
    }
}

def configureJob() {
    // Paths are relative to Common. Dispatch and artifact permissions must agree.
    def groups = ['tgoskits-preflight': 'static', 'tgoskits-workspace': 'workspace',
                  '../ArceOS/tgoskits-arceos': 'arceos', '../StarryOS/tgoskits-starryos': 'starry',
                  '../AxVisor/tgoskits-axvisor': 'axvisor']
    def special = ['tgoskits-starry-apps': 'starry-apps', 'tgoskits-axvisor-nightly': 'axvisor-nightly',
                   'tgoskits-benchmarks': 'benchmarks']
    def job = env.JOB_BASE_NAME
    String phase = null
    for (String path : groups.keySet()) {
        if (path == job || path.endsWith('/' + job)) { phase = groups[path] }
    }
    def schedules = ['tgoskits-ci': '0 0 * * *', 'tgoskits-starry-apps': '0 2 * * *', 'tgoskits-axvisor-nightly': '20 3 * * *',
                     'tgoskits-benchmarks': '40 5 * * *']
    if (!phase && !special[job] && job != 'tgoskits-ci') {
        error "Unknown Jenkins job: ${job}"
    }
    def fields = [string(name: 'CI_REF', defaultValue: '', description: 'Branch to test, e.g. dev or feature/example. Leave empty for the default branch.')]
    if (phase || job == 'tgoskits-ci') {
        fields += [choice(name: 'CI_SOURCE', choices: ['github', 'atomgit']),
                   choice(name: 'TEST_SCOPE', choices: ['ci', 'cargo', 'qemu-standard', 'qemu', 'sg2002', 'visionfive2'])]
    }
    if (job == 'tgoskits-starry-apps') {
        fields += [string(name: 'APPS', defaultValue: ''), string(name: 'ARCHES', defaultValue: ''),
                   booleanParam(name: 'RUN_CLIPPY_ALL', defaultValue: false)]
    }
    if (phase) {
        fields += [string(name: 'CHECK_ID', defaultValue: '', description: 'Optional exact check ID'),
                   string(name: 'PARENT_BUILD', defaultValue: '', description: 'Replay one CHECK_ID using the archived plan and revision of this tgoskits-ci build.')]
    }
    // Bootstrap before layout.py is available. Verified against the deployment inventory.
    String agentPool = 'linux && (qcls1-01 || qcls1-02 || qcls1-03 || qcls1-04 || qcls2-01 || qcls2-02 || qcls2-03 || qcls2-04)'
    def triggers = []
    if (schedules[job] && env.TGOSKITS_SCHEDULES == 'true') {
        triggers << cron("TZ=Asia/Shanghai\n${schedules[job]}")
    }
    def registering = !params.containsKey('CI_REF') || params.CI_REF?.startsWith('register:')
    def settings = [parameters(fields), pipelineTriggers(triggers),
                    buildDiscarder(logRotator(daysToKeepStr: '14', numToKeepStr: '30', artifactNumToKeepStr: job == 'tgoskits-ci' ? '30' : '10'))]
    if (special[job]) { settings << disableConcurrentBuilds() }
    if (job == 'tgoskits-ci') {
        settings << copyArtifactPermission(groups.keySet().join(','))
    } else if (phase == 'static') {
        settings << copyArtifactPermission('tgoskits-ci')
    }
    properties(settings)
    if (registering) {
        echo 'Registered Pipeline parameters. Use Build with Parameters to start the job.'
        currentBuild.result = 'NOT_BUILT'
        return null
    }
    def timer = currentBuild.getBuildCauses('hudson.triggers.TimerTrigger$TimerTriggerCause')
    String event = timer ? 'schedule' : env.CI_EVENT
    if (!(event in ['workflow_dispatch', 'push', 'pull_request', 'schedule'])) { error 'Invalid CI event' }
    int budget = phase == 'static' ? 75 : (phase ? 150 : 240)
    String parent = params.PARENT_BUILD ?: ''
    boolean replay = parent && params.CHECK_ID
    if (parent && (!phase || !(parent ==~ /[1-9][0-9]*/))) {
        error 'Invalid controller plan parameters'
    }
    String gate = ''
    if (job == 'tgoskits-ci' && env.CI_SOURCE == 'github' && env.PLAN_REQUEST.startsWith('gh-')) {
        String scope = params.TEST_SCOPE ?: 'ci'
        gate = scope == 'ci' ? 'Jenkins / CI' : "Jenkins / ${scope}"
    }
    int imageWait = gate && event == 'push' && env.GIT_CI_BRANCH in ['main', 'dev'] && !env.TG_RETRY_PLAN ? 60 : 0
    return [job: job, phase: phase, mode: special[job] ?: 'main', groups: groups, agentPool: agentPool,
            event: event, parent: parent, replay: replay, gate: gate, imageWait: imageWait, budget: budget]
}

// The parent archive or checkout establishes the trusted control directory.
// No helper from the revision under test may run before that point.
def planOnNode(Map config, Map progress, List pins) {
    String parent = config.parent
    String phase = config.phase
    String event = config.event
    String sha
    def context = ["CI_EVENT=${event}", "TEST_SCOPE=${params.TEST_SCOPE ?: 'ci'}"]
    if (parent) {
        // Child planning only consumes the parent's trusted snapshot. Each test
        // still checks out and verifies its own copy of the pinned revision.
        dir(env.CONTROL_DIR) {
            copyArtifacts projectName: '/TGOSKits/Common/tgoskits-ci', selector: specific(parent),
                          filter: controlFiles() + ',target/jenkins/report/matrix.json', fingerprintArtifacts: false
            def archived = withEnv(["PLAN_PHASE=${phase}", "CHECK_ID=${params.CHECK_ID ?: ''}",
                                    "PARENT_BUILD=${parent}"]) {
                // Verify the archived identity before checkout can pin a revision.
                sh(returnStdout: true, script: 'python3 -B scripts/jenkins/planning/archived_plan.py').readLines()
            }
            sha = archived[0]
            event = archived[1].substring('CI_EVENT='.length())
            context = archived.drop(1)
        }
        sh 'python3 "$CONTROL_DIR/scripts/jenkins/runtime/resources.py" plan'
    } else {
        progress.stage = 'Git checkout'
        sha = withEnv(context) { checkoutRevision(env.TG_TEST_SHA ?: env.TG_CONTROL_SHA, true, progress) }
        echo 'Jenkins checkout verified'
    }
    progress.stage = 'Plan'
    def planner = loadControl('common/plan')
    if (config.imageWait && !pins) {
        dir(env.CONTROL_DIR) {
            pins = planner.publishedImages()
            if (!pins) { stash name: 'image-inputs', includes: controlFiles() }
        }
        if (!pins) { return [waiting: planner] }
    }
    boolean publish = parent && !config.replay && env.CI_SOURCE == 'github' &&
        context.any { it.startsWith('PLAN_REQUEST=gh-') } &&
        currentBuild.getBuildCauses().any { cause ->
            cause.upstreamProject == 'TGOSKits/Common/tgoskits-ci' &&
                cause.upstreamBuild.toString() == parent
        }
    sh 'test ! -e target && test ! -L target'
    currentBuild.description = "${sha.take(12)} · ${event}"
    planner.saveInputs(this, sha, parent, progress)
    if (config.replay) { currentBuild.description = "${sha.take(12)} · replay #${parent} · ${params.CHECK_ID}" }
    def plan = [mode: config.mode, sha: sha, context: context]
    withEnv(context + pins + ["PLAN_MODE=${config.mode}", "PLAN_SHA=${sha}",
             "PARENT_BUILD=${parent}", "PLAN_BUILD=${parent ?: env.BUILD_NUMBER}",
             "PLAN_PHASE=${phase ?: ''}", "CHECK_ID=${params.CHECK_ID ?: ''}"]) {
        if (config.job == 'tgoskits-ci') {
            plan.coordinator = loadControl('common/controller')
        } else {
            plan.runner = loadControl('common/runner')
            if (publish) { plan.publisher = loadControl('common/checks') }
            if (config.mode == 'benchmarks') { plan.coordinator = loadControl('performance/benchmarks') }
        }
        plan.rows = planner.readRows(config.agentPool, publish, config.replay)
    }
    planner.savePlan(this, plan.rows, parent, config.gate != '', progress)
    return plan
}

def executePlan(Map config, Map childResults, Map progress) {
    def plan
    String pool = config.agentPool
    stage('Plan') {
        temporaryNode(pool) { plan = planOnNode(config, progress, []) }
        if (plan.waiting) {
            // Release the planning workspace during publication and re-pin the same revision.
            progress.stage = 'Waiting for published images'
            echo 'Waiting for the standard and LVZ images for this revision'
            def pins = plan.waiting.awaitPublishedImages(pool, config.imageWait)
            temporaryNode(pool) { plan = planOnNode(config, progress, pins) }
        }
    }
    if (config.job == 'tgoskits-ci') {
        progress.phases = plan.rows.collect { it.phase }
        progress.stage = 'Tests'
        plan.coordinator.execute(plan.rows, config.groups, childResults, progress) { Closure report ->
            temporaryNode(pool, report)
        }
    } else if (config.mode == 'benchmarks') {
        plan.coordinator.execute(plan.rows) { entries ->
            plan.runner.runRows(this, [mode: config.mode, rows: entries, sha: plan.sha])
        }
    } else {
        withEnv(plan.context) { plan.runner.runRows(this, plan) }
    }
}

def runPipeline() {
    def config = configureJob()
    if (!config) { return }
    def childResults = [:]
    def progress = [stage: 'Waiting for an agent']
    if (config.job == 'tgoskits-ci' && env.TG_RETRY_PLAN) {
        progress.retryOf = env.TG_RETRY_PLAN.tokenize('.')[0]
    }
    def work = {
        timeout(time: config.budget + config.imageWait, unit: 'MINUTES') {
            executePlan(config, childResults, progress)
        }
    }
    withCheck(config.gate, env.TG_TEST_SHA, [children: childResults, progress: progress]) { heartbeat ->
        if (config.gate) { watchWorkflow(env.TG_TEST_SHA, work, heartbeat, childResults, progress) } else { work() }
    }
}
