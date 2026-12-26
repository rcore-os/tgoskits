// Configure each Pipeline from SCM with this script and its own stable job name.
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
def finishStep(boolean completed, String label, Closure action) {
    try {
        action()
    } catch (Exception failure) {
        if (completed) { throw failure }
        echo "WARNING: ${label} also failed. Preserving the original failure."
    }
}

def temporaryNode(String label, Closure body) {
    long requested = System.currentTimeMillis()
    node(label) {
        long queued = System.currentTimeMillis() - requested
        cleanWorkspaceFiles()
        String control = "${pwd(tmp: true)}/tgoskits-control"
        withEnv(["CONTROL_DIR=${control}", "GIT_CI_URL=${scm.userRemoteConfigs[0].url}", "CI_QUEUE_MS=${queued}"]) {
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
                    finishStep(completed, 'Workspace cleanup') {
                        if (cleanWorkspaceFiles() == 'repair' && !interrupted) { recoverGitCache() }
                    }
                    cleaned = true
                } finally {
                    finishStep(completed && cleaned, 'Control directory cleanup') {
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
    checkout scmGit(branches: sha ? [[name: sha]] : scm.branches,
                    userRemoteConfigs: scm.userRemoteConfigs,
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
    return actual
}

// The test revision never supplies code to load or execute on the agent.
// Use the configured SCM branch already fetched by the planning checkout.
def controlFiles() {
    return 'jenkins/pipelines/**/*.groovy,scripts/jenkins/**/*.py,scripts/test/ci_impact.py,scripts/test/ci_suite.py,drivers/net/aic8800/firmware.sha256,virtualization/axvm/tests/guests/virq/inputs.toml,audit-run,cache-generation-ms'
}

// A manual deployment may already have verified this exact control revision on both hosts.
def auditedControl(String sha) {
    if (!sha || env.JOB_BASE_NAME != 'tgoskits-ci' || params.CI_EVENT != 'workflow_dispatch' ||
        params.SINCE_REF || params.BASE_REF || params.CI_REF) { return false }
    return dir(env.CONTROL_DIR) {
        try {
            copyArtifacts projectName: '/TGOSKits/System/tgoskits-maintenance', selector: specific('lastStableBuild'),
                          filter: controlFiles() + ',audit-key,audit-time', optional: true, fingerprintArtifacts: false
            int status = withEnv(["AUDIT_BRANCH=${scm.branches[0].name}", "AUDIT_SHA=${sha}"]) {
                sh(returnStatus: true, script: '''#!/usr/bin/env bash
set -euo pipefail
test -f audit-key && test -f audit-run && test -f audit-time || exit 1
grep -qxE 'tgoskits-maintenance-[0-9]+' audit-run
grep -qxE '[0-9]{10}' audit-time
age=$(( $(date +%s) - $(cat audit-time) ))
(( age >= 0 && age < 86400 ))
test -s scripts/jenkins/runtime/git_reference.py
test -s jenkins/pipelines/common/controller.groovy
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

def controlRevision() {
    return withEnv(["CONTROL_BRANCH=${scm.branches[0].name}"]) {
        return sh(returnStdout: true, script: '''#!/usr/bin/env bash
set -euo pipefail
case "$CONTROL_BRANCH" in
    refs/heads/*) branch=${CONTROL_BRANCH#refs/heads/} ;;
    refs/remotes/origin/*) branch=${CONTROL_BRANCH#refs/remotes/origin/} ;;
    '*/'*|origin/*) branch=${CONTROL_BRANCH#*/} ;;
    *) branch=$CONTROL_BRANCH ;;
esac
git check-ref-format "refs/heads/$branch"
git --no-replace-objects rev-parse --verify "refs/remotes/origin/$branch"
''').trim()
    }
}

def snapshotControl(String revision) {
    if (!(revision ==~ /[0-9a-f]{40}/)) { error 'Invalid Jenkins control revision' }
    echo "Jenkins control revision ${revision}"
    withEnv(["CONTROL_SHA=${revision}"]) {
        sh '''#!/usr/bin/env bash
set -euo pipefail
mkdir -p "$CONTROL_DIR"
# An older control revision may not contain the optional firmware manifest.
files=(jenkins/pipelines scripts/jenkins scripts/test/ci_impact.py scripts/test/ci_suite.py)
manifest=$(git --no-replace-objects ls-tree --name-only "${CONTROL_SHA}^{commit}" -- drivers/net/aic8800/firmware.sha256)
if [[ -n "$manifest" ]]; then files+=("$manifest"); fi
guest=virtualization/axvm/tests/guests/virq/inputs.toml
if git --no-replace-objects cat-file -e "${CONTROL_SHA}:$guest"; then files+=("$guest"); fi
git --no-replace-objects archive "${CONTROL_SHA}^{commit}" "${files[@]}" |
    tar -x -C "$CONTROL_DIR"
'''
    }
}

def loadControl(String name) {
    dir(env.CONTROL_DIR) { load "jenkins/pipelines/${name}.groovy" }
}

def recoverGitCache() {
    // Recovery is best-effort. An interrupted build must still stop.
    try {
        if (sh(returnStatus: true, script: 'python3 "$CONTROL_DIR/scripts/jenkins/runtime/git_reference.py" repair') != 0) {
            echo 'Git repair deferred. The next checkout or audit will retry.'
        }
    } catch (InterruptedException stop) {
        throw stop
    } catch (Exception unavailable) {
        echo 'Git recovery helper unavailable. The next checkout or audit will retry.'
    }
}

def checkoutRevision(String sha, boolean planning = false) {
    if (sha && !(sha ==~ /[0-9a-f]{40}/)) { error 'Expected a full commit SHA' }
    String parent = params.PARENT_BUILD ?: ''
    String run = parent ? "tgoskits-ci-${parent}" : "${env.JOB_BASE_NAME}-${env.BUILD_NUMBER}"
    String helper = 'python3 "$CONTROL_DIR/scripts/jenkins/runtime/git_reference.py"'
    String fallbackSeed = "${helper} seed --verify-cache"
    withEnv(["GIT_CI_RUN=${run}"]) {
        boolean audited = planning && !parent && auditedControl(sha)
        if (!planning || parent || audited) {
            if (!audited) {
                dir(env.CONTROL_DIR) {
                    if (planning) {
                        copyArtifacts projectName: '/TGOSKits/Common/tgoskits-ci', selector: specific(parent),
                                      filter: controlFiles(), fingerprintArtifacts: false
                    } else {
                        unstash 'control'
                    }
                }
            }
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
        String controlSha = ''
        String seed = "${helper} seed"
        try {
            scmCheckout(sha, reference)
            actual = checkedHead(sha)
            controlSha = controlRevision()
            snapshotControl(controlSha)
        } catch (Exception failure) {
            if (!reference || failure instanceof InterruptedException) { throw failure }
            echo 'Git reference checkout or control snapshot failed. Retrying without the cache.'
            // A broken archive can leave a partial tree outside the workspace.
            dir(env.CONTROL_DIR) { deleteDir() }
            cleanWorkspaceFiles()
            referenceLease('start')
            scmCheckout(actual, '', false)
            actual = checkedHead(actual)
            snapshotControl(controlSha ?: controlRevision())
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

// Only the daily build optimization is optional. Never catch a test or a cancellation.
def optionalTool(Closure transfer) {
    try {
        transfer()
        return true
    } catch (InterruptedException stop) {
        throw stop
    } catch (Exception unavailable) {
        echo 'Preflight tool transfer failed. Falling back to cargo xtask.'
        return false
    }
}

// Checkout can fail before any Python helpers are available. Write only trusted
// identifiers in the control directory, never the raw SCM exception or partial checkout.
def preparationFailure(String id, String step) {
    String agent = env.NODE_NAME ==~ /[A-Za-z0-9_.-]+/ ? env.NODE_NAME : 'unknown'
    String message = "Infrastructure failure during ${step} [node=${agent}]"
    String folder = "target/jenkins/checks/${id}"
    dir(env.CONTROL_DIR) {
        writeFile file: "${folder}/test.log", text: "${message}. See the Jenkins stage console.\n"
        writeFile file: "${folder}/report.xml", text: """<testsuite name="checks/${id}" tests="1" failures="1">
<testcase classname="checks.${id}" name="preparation"><failure message="${message}"/></testcase>
</testsuite>"""
        try {
            junit testResults: "${folder}/report.xml"
        } finally {
            archiveArtifacts artifacts: "${folder}/report.xml,${folder}/test.log", followSymlinks: false
        }
    }
}

def checkBranch(Map row, String sha) {
    return {
        stage(row.id) {
            temporaryNode(row.label) {
                String dirName = "target/jenkins/checks/${row.id}"
                withEnv(["OUT=${pwd()}/${dirName}", "JOB_KEY=checks/${row.id}", "CHECK_ID=${row.id}"]) {
                    String step = 'checkout'
                    long checkoutMs
                    def reporter
                    try {
                        long started = System.currentTimeMillis()
                        checkoutRevision(sha)
                        checkoutMs = System.currentTimeMillis() - started
                        step = 'plan restore'
                        sh 'test ! -e target && test ! -L target'
                        unstash 'matrix'
                        step = 'xtask restore'
                        if (row.xtask) {
                            if (!optionalTool({ unstash 'prepared-xtask' })) {
                                dir('target/jenkins/prepared') { deleteDir() }
                            }
                        } else if (row.phase in ['starry_performance', 'starry_board_performance']) {
                            unstash 'prepared-xtask'
                        }
                        step = 'check setup'
                        sh 'mkdir -p "$OUT" && cp "target/jenkins/plan/$CHECK_ID.json" "$CONTROL_DIR/record.json"'
                        reporter = loadControl('common/report')
                    } catch (InterruptedException stop) {
                        throw stop
                    } catch (Exception failure) {
                        finishStep(false, "Preparation report for ${row.id}") {
                            preparationFailure(row.id, step)
                        }
                        throw failure
                    }
                    boolean completed = false
                    try {
                        boolean needsTool = row.phase == 'starry_build'
                        withEnv(["CI_CHECKOUT_MS=${checkoutMs}", "CI_STASH_XTASK=${needsTool}"]) {
                            // Queued children can load a two-argument reporter from an older parent.
                            def published = reporter.runTest(
                                'python3 "$CONTROL_DIR/scripts/jenkins/pipeline/run_check.py" "$CONTROL_DIR/record.json"',
                                row.minutes)
                            if (needsTool && published != 'prepared-xtask') {
                                // Legacy reporters leave the mandatory transfer to the caller.
                                stash name: 'prepared-xtask', includes: 'target/jenkins/prepared/tg-xtask'
                            }
                        }
                        if (row.id == 'sync-lint' && row.phase == 'static' && params.PARENT_BUILD) {
                            optionalTool {
                                archiveArtifacts artifacts: 'target/jenkins/prepared/tg-xtask', followSymlinks: false
                            }
                        }
                        completed = true
                    } finally {
                        finishStep(completed, "Log archive for ${row.id}") {
                            archiveArtifacts artifacts: "${dirName}/*.*", allowEmptyArchive: true, followSymlinks: false
                        }
                    }
                }
            }
        }
    }
}

def runRows(List rows, String sha) {
    if (!rows) { error 'No checks selected for this job' }
    def tasks = [:]
    for (def row in rows) { tasks[row.id] = checkBranch(row, sha) }
    tasks.failFast = false
    parallel tasks
}

// Verify the archived plan before checkout can pin a revision in the host cache.
def replayContext() {
    return sh(returnStdout: true, script: '''python3 - <<'PY'
import json
import os
import re
from pathlib import Path
plan = json.loads(Path("target/jenkins/report/matrix.json").read_text())
identity = plan["identity"]
sha = identity["PLAN_SHA"]
if identity["PLAN_BUILD"] != os.environ["PARENT_BUILD"] or not re.fullmatch("[0-9a-f]{40}", sha):
    raise SystemExit("Invalid archived build or revision")
if os.getenv("EXPECTED_SHA") and os.environ["EXPECTED_SHA"] != sha:
    raise SystemExit("EXPECTED_SHA does not match the archived build")
checks = [row for row in plan["rows"] if row["id"] == os.environ["CHECK_ID"]]
if len(checks) != 1 or checks[0]["phase"] != os.environ["PLAN_PHASE"]:
    raise SystemExit("Expected exactly one matching archived check in this pipeline")
if identity["CI_EVENT"] not in ("pull_request", "push", "workflow_dispatch", "schedule"):
    raise SystemExit("Unknown archived CI event")
if not identity["PLAN_REQUEST"]:
    raise SystemExit("Missing archived request ID")
print(sha)
for key in ("CI_EVENT", "TEST_SCOPE", "SINCE_REF", "PLAN_REQUEST"):
    value = identity[key]
    if not isinstance(value, str) or len(value.splitlines()) > 1 or value != value.strip():
        raise SystemExit(f"Invalid archived {key}")
    print(f"{key}={value}")
PY
''').readLines()
}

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
def fields = [string(name: 'EXPECTED_SHA', defaultValue: ''), string(name: 'REQUEST_ID', defaultValue: '')]
if (phase || job == 'tgoskits-ci') {
    fields += [choice(name: 'TEST_SCOPE', choices: ['ci', 'cargo', 'qemu-standard', 'qemu', 'sg2002', 'visionfive2']),
               choice(name: 'CI_EVENT', choices: ['workflow_dispatch', 'push', 'pull_request', 'schedule']),
               string(name: 'SINCE_REF', defaultValue: ''), string(name: 'BASE_REF', defaultValue: ''),
               string(name: 'CI_REF', defaultValue: '')]
}
if (job == 'tgoskits-ci') {
    fields << string(name: 'CLIPPY_TREE_BASE', defaultValue: '', description: 'Previously verified push SHA')
}
if (job == 'tgoskits-starry-apps') {
    fields += [string(name: 'APPS', defaultValue: ''), string(name: 'ARCHES', defaultValue: ''),
               booleanParam(name: 'RUN_CLIPPY_ALL', defaultValue: false)]
}
if (phase) {
    fields += [string(name: 'CHECK_ID', defaultValue: '', description: 'Optional exact check ID'),
               string(name: 'PARENT_BUILD', defaultValue: '', description: 'Replay one CHECK_ID from this tgoskits-ci build. EXPECTED_SHA is optional and must match if supplied.')]
}
// Bootstrap before layout.py is available. Verified against the deployment inventory.
String agentPool = 'linux && (qcls1-01 || qcls1-02 || qcls1-03 || qcls1-04 || qcls2-01 || qcls2-02 || qcls2-03 || qcls2-04)'
def triggers = []
if (schedules[job] && env.TGOSKITS_SCHEDULES == 'true') {
    triggers << cron("TZ=Asia/Shanghai\n${schedules[job]}")
}
def registering = !params.containsKey('EXPECTED_SHA') || params.EXPECTED_SHA == 'register-only'
def settings = [parameters(fields), pipelineTriggers(triggers),
                buildDiscarder(logRotator(daysToKeepStr: '14', numToKeepStr: '30', artifactNumToKeepStr: '10'))]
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
    return
}
def timer = currentBuild.getBuildCauses('hudson.triggers.TimerTrigger$TimerTriggerCause')
String event = timer ? 'schedule' : (params.CI_EVENT ?: 'workflow_dispatch')
String mode = special[job] ?: 'main'
String sha
def coordinator
def rows = []
int budget = phase == 'static' ? 75 : (phase ? 150 : 240)
String parent = params.PARENT_BUILD ?: ''
boolean replay = parent && params.CHECK_ID
def context = ["CI_EVENT=${event}", "TEST_SCOPE=${params.TEST_SCOPE ?: 'ci'}",
               "PLAN_REQUEST=${params.REQUEST_ID ?: env.BUILD_TAG}"]
if (parent && (!phase || !(parent ==~ /[1-9][0-9]*/) || (!replay && (!params.EXPECTED_SHA || !params.REQUEST_ID)))) {
    error 'Invalid controller plan parameters'
}
timeout(time: budget, unit: 'MINUTES') {
    stage('Plan') {
        temporaryNode(agentPool) {
            String expected = params.EXPECTED_SHA ?: ''
            if (replay) {
                dir(env.CONTROL_DIR) {
                    copyArtifacts projectName: '/TGOSKits/Common/tgoskits-ci', selector: specific(parent),
                                  filter: 'target/jenkins/report/matrix.json', fingerprintArtifacts: false
                    def archived = withEnv(["PLAN_PHASE=${phase}", "CHECK_ID=${params.CHECK_ID}",
                                            "PARENT_BUILD=${parent}", "EXPECTED_SHA=${expected}"]) {
                        replayContext()
                    }
                    expected = archived[0]
                    context = archived.drop(1)
                }
            }
            sha = checkoutRevision(expected, true)
            sh 'test ! -e target && test ! -L target'
            dir(env.CONTROL_DIR) {
                // A late child must keep the ordering of its parent's control snapshot.
                if (!parent && !fileExists('cache-generation-ms')) {
                    writeFile file: 'cache-generation-ms', text: currentBuild.startTimeInMillis.toString()
                }
                if (job == 'tgoskits-ci') { archiveArtifacts artifacts: controlFiles(), followSymlinks: false }
                else { stash name: 'control', includes: controlFiles() }
            }
            currentBuild.description = "${sha.take(12)} · ${event}"
            if (replay) {
                sh 'mkdir -p target/jenkins/report && cp "$CONTROL_DIR/target/jenkins/report/matrix.json" target/jenkins/report/'
                currentBuild.description = "${sha.take(12)} · replay #${parent} · ${params.CHECK_ID}"
            } else if (parent) {
                copyArtifacts projectName: '/TGOSKits/Common/tgoskits-ci', selector: specific(parent),
                              filter: 'target/jenkins/report/matrix.json', fingerprintArtifacts: false
            }
            withEnv(context + ["PLAN_MODE=${mode}", "PLAN_SHA=${sha}",
                     "PARENT_BUILD=${parent}", "PLAN_BUILD=${parent ?: env.BUILD_NUMBER}",
                     "PLAN_PHASE=${phase ?: ''}", "CHECK_ID=${params.CHECK_ID ?: ''}"]) {
                if (job == 'tgoskits-ci') {
                    coordinator = loadControl('common/controller')
                } else if (mode == 'benchmarks') {
                    coordinator = loadControl('performance/benchmarks')
                }
                def output = sh(returnStdout: true, script: 'python3 "$CONTROL_DIR/scripts/jenkins/pipeline/plan.py"')
                for (String line : output.readLines()) {
                    def parts = line.split('\\t')
                    if ((parts.size() != 4 && !(parts.size() == 5 && parts[4] == 'xtask')) ||
                        !(parts[1] ==~ /[a-z0-9][a-z0-9-]*/)) {
                        error 'Invalid matrix record'
                    }
                    // The control snapshot may predate the current lab inventory.
                    rows << [phase: parts[0], id: parts[1], label: agentPool, minutes: parts[3].toInteger(), xtask: parts.size() == 5]
                }
                if (replay) {
                    // Older archived planners return every row for this phase.
                    rows = rows.findAll { it.phase == phase && it.id == params.CHECK_ID }
                    if (rows.size() != 1) { error 'Expected exactly one matching archived check' }
                }
            }
            if (!parent) {
                archiveArtifacts artifacts: 'target/jenkins/report/*.json', followSymlinks: false
            }
            if (job != 'tgoskits-ci') {
                stash name: 'matrix', includes: 'target/jenkins/plan/*.json'
                if (rows.any { it.xtask }) {
                    boolean ready = optionalTool {
                        String tool = 'target/jenkins/prepared/tg-xtask'
                        copyArtifacts projectName: '/TGOSKits/Common/tgoskits-ci', selector: specific(parent),
                                      filter: tool, fingerprintArtifacts: false
                        stash name: 'prepared-xtask', includes: tool
                    }
                    if (!ready) { rows.each { it.xtask = false } }
                }
            }
        }
    }
    if (job == 'tgoskits-ci') {
        coordinator.execute(rows, sha, groups, event) { Closure report ->
            temporaryNode(agentPool, report)
        }
    } else if (mode == 'benchmarks') {
        coordinator.execute(rows, sha) { entries, revision -> runRows(entries, revision) }
    } else {
        withEnv(context) { runRows(rows, sha) }
    }
}
