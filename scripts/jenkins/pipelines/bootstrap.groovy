// Installed inline so no SCM is contacted before source selection.
String ref = params.CI_REF ?: ''
String expected = '', control = '', request = '', event = 'workflow_dispatch', since = ''
// A colon cannot occur in a Git branch. Automated triggers pin their event revision here.
String hybrid = ''
String retryPlan = ''
String prNumber = '', prTarget = ''
if (ref.startsWith('ci:')) {
    def parts = ref.split(':', -1)
    int fieldCount = parts.size()
    if (fieldCount >= 8 && parts[-1].startsWith('retry=')) {
        retryPlan = parts[-1].substring(6)
        if (env.JOB_BASE_NAME != 'tgoskits-ci' || params.CI_SOURCE == 'atomgit' ||
            !parts[2].startsWith('gh-') || !(retryPlan ==~ /[1-9][0-9]*[.][1-9][0-9]*[.][a-z0-9,-]+/)) {
            error 'Invalid retry selector'
        }
        // Count only the base fields. Jenkins rejects take(Object[], int).
        fieldCount -= 1
    }
    if (fieldCount == 8 && parts[7].startsWith('target=')) {
        prTarget = parts[7].substring(7)
        if (!(prTarget in ['main', 'dev', 'jenkins-test', 'feat/ci-jenkins-qemu']) ||
            !parts[6].startsWith('refs/pull/')) { error 'Invalid PR target' }
        fieldCount -= 1
    }
    if (fieldCount != 7) { error 'Invalid CI reference' }
    expected = parts[1]
    request = parts[2]
    event = parts[3]
    since = parts[4]
    String base = parts[5]
    ref = parts[6]
    if (!(expected ==~ /[0-9a-f]{40}/) || !(request ==~ /gh-[1-9][0-9]*-[1-9][0-9]*|[0-9a-f]{32}|atomgit-[0-9]+/) ||
        (since && (!(since ==~ /[0-9a-f]{40}/) || since == '0' * 40)) ||
        (base && (!(base ==~ /[0-9a-f]{40}/) || base == '0' * 40))) {
        error 'Invalid CI request'
    }
    if (event in ['full', 'incremental']) {
        hybrid = event
        event = base ? 'pull_request' : (ref ? 'push' : 'workflow_dispatch')
        if (hybrid == 'incremental' && (!since || event == 'workflow_dispatch' ||
            ref in ['refs/heads/dev', 'refs/heads/main'])) {
            error 'Invalid hybrid plan'
        }
    } else {
        if (base || !(event in ['push', 'pull_request', 'workflow_dispatch'])) { error 'Invalid CI request' }
        if (event == 'pull_request') { base = since }
    }
    if (event == 'pull_request' && !base) { error 'Missing PR base' }
    control = base ?: expected
    if (ref.startsWith('refs/pull/')) {
        if (!(ref ==~ 'refs/pull/[1-9][0-9]*/head') || !request.startsWith('gh-') ||
            event != 'pull_request') { error 'Invalid PR reference' }
        prNumber = ref.split('/')[2]
        ref = ''
    } else if (ref && (event != 'push' || !ref.startsWith('refs/heads/'))) {
        error 'Invalid push reference'
    }
} else if (ref.startsWith('register:')) {
    control = ref.substring(9)
    if (!(control ==~ /[0-9a-f]{40}/)) { error 'Invalid registration revision' }
    ref = ''
}
String branch = ref.replaceFirst('^refs/heads/', '')
boolean dailyTimer = env.JOB_BASE_NAME == 'tgoskits-ci' &&
    !currentBuild.getBuildCauses('hudson.triggers.TimerTrigger$TimerTriggerCause').isEmpty()
if (!branch && (dailyTimer || env.JOB_BASE_NAME in ['tgoskits-starry-apps', 'tgoskits-axvisor-nightly', 'tgoskits-benchmarks'])) {
    branch = env.TGOSKITS_BRANCH ?: ''
}
String source = params.CI_SOURCE ?: 'github'
String parent = params.PARENT_BUILD ?: ''
if (parent && !(parent ==~ /[1-9][0-9]*/)) { error 'Invalid parent build' }
def repos = [github: 'https://github.com/rcore-os/tgoskits.git',
             atomgit: 'https://gitcode.com/rcore-os/tgoskits.git']
def entry
String revision = ''
timeout(time: 10, unit: 'MINUTES') {
    node('linux && (qcls1-01 || qcls1-02 || qcls1-03 || qcls1-04 || qcls2-01 || qcls2-02 || qcls2-03 || qcls2-04)') {
        dir("${pwd(tmp: true)}/tg-bootstrap") {
            deleteDir()
            try {
                String path = 'scripts/jenkins/pipelines/pipeline.groovy'
                if (parent) {
                    copyArtifacts projectName: '/TGOSKits/Common/tgoskits-ci', selector: specific(parent),
                                  filter: "ci-source,ci-branch,${path}", fingerprintArtifacts: false
                    source = readFile('ci-source').trim()
                    branch = readFile('ci-branch').trim()
                }
                if (!repos.containsKey(source)) { error 'Unknown CI source' }
                if (source == 'atomgit' && !branch) { error 'AtomGit requires CI_REF' }
                if (!parent) {
                    deleteDir()
                    withEnv(["BOOT_SHA=${control}", "GIT_CI_BRANCH=${branch}", "BOOT_REPO=${repos[source]}", 'GIT_TERMINAL_PROMPT=0']) {
                        retry(2) {
                            revision = sh(returnStdout: true, script: '''#!/usr/bin/env bash
set -euo pipefail
git init -q
git remote remove origin 2>/dev/null || true
git remote add origin "$BOOT_REPO"
ref=HEAD
if [[ -n "${GIT_CI_BRANCH:-}" ]]; then
    git check-ref-format "refs/heads/$GIT_CI_BRANCH"
    ref="refs/heads/$GIT_CI_BRANCH"
fi
path=scripts/jenkins/pipelines/pipeline.groovy
mkdir -p scripts/jenkins/pipelines
export GIT_NO_REPLACE_OBJECTS=1
# Leave time for a pinned fallback and retry. Reading a filtered blob may also contact origin.
if timeout -k 5s 90s git -c protocol.version=2 fetch --no-tags --depth=1 --filter=blob:none origin "${BOOT_SHA:-$ref}" &&
   timeout -k 5s 90s git show "FETCH_HEAD:$path" >"$path"; then
    actual=$(git rev-parse --verify 'FETCH_HEAD^{commit}')
else
    status=$?
    if [[ "$status" == 124 || "$status" == 137 ]]; then
        echo 'Git bootstrap timed out' >&2
    fi
    # Manual branch resolution and AtomGit always require a live remote.
    [[ "$BOOT_REPO" == https://github.com/rcore-os/tgoskits.git && "${BOOT_SHA:-}" =~ ^[0-9a-f]{40}$ ]]
    root="${TGOSKITS_CACHE_DIR:-$HOME/.cache/tgoskits-jenkins}/git"
    repo="$root/tgoskits.git"
    [[ "$root" = /* && ! -L "$root" && ! -L "$root/tgoskits.lock" ]]
    exec 9>>"$root/tgoskits.lock"
    flock -s -w 15 9
    for item in "$repo" "$repo/objects" "$repo/config" "$repo/refs" "$repo/objects/info/alternates" "$repo/tgoskits-repair"; do
        [[ ! -L "$item" ]]
    done
    [[ ! -e "$repo/objects/info/alternates" && ! -e "$repo/tgoskits-repair" ]]
    export GIT_DIR="$repo"
    [[ "$(git rev-parse --is-bare-repository)" = true ]]
    [[ "$(git config --local --no-includes --get tgoskits.cacheVersion)" = 2 ]]
    actual=$(git rev-parse --verify "$BOOT_SHA^{commit}")
    git show "$actual:$path" >"$path"
    echo 'Using pinned bootstrap from the Git cache.' >&2
fi
[[ -z "${BOOT_SHA:-}" || "$actual" == "$BOOT_SHA" ]]
echo "$actual"
''').trim()
                            if (!(revision ==~ /[0-9a-f]{40}/)) { error 'Invalid control revision' }
                        }
                    }
                }
                echo 'Jenkins bootstrap verified'
                if (!readFile(path).contains('def runPipeline()')) { error 'Publish the shared Pipeline before deployment' }
                withEnv(['TG_BOOTSTRAP_LOAD=true']) { entry = load path }
            } finally {
                deleteDir()
            }
        }
    }
}
// Release the executor before waiting on the other pipelines.
withEnv(["TG_RETRY_PLAN=${retryPlan}", "TG_HYBRID_PLAN=${hybrid}", "TG_TEST_SHA=${expected}", "TG_CONTROL_SHA=${revision}", "GIT_CI_BRANCH=${branch}", "CI_SOURCE=${source}",
         "TG_PR_NUMBER=${prNumber}", "TG_PR_TARGET=${prTarget}", "CI_REF=${ref}", "CI_EVENT=${event}", "SINCE_REF=${since}",
         "PLAN_REQUEST=${request ?: env.BUILD_TAG}", "GIT_CI_URL=${repos[source]}"]) {
    entry.runPipeline()
}
