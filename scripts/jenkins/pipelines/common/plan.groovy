// Plan inputs are read from the pinned control directory. Stash only resolved records.
// Probe the exact inputs and pass the same digests to the plan, even on another host.
def publishedImages() {
    sh 'python3 scripts/jenkins/runtime/docker_images.py probe'
    def refs = readJSON(file: 'docker-refs.json', returnPojo: true)
    if (!refs.standard || !refs.lvz) { return [] }
    return ["TGOSKITS_STANDARD_DIGEST=" + refs.standard.split('@')[1],
            "TGOSKITS_LVZ_DIGEST=" + refs.lvz.split('@')[1]]
}

def awaitPublishedImages(String pool, int minutes) {
    def pins = []
    timeout(time: minutes, unit: 'MINUTES') {
        while (!pins) {
            sleep time: 60, unit: 'SECONDS'
            node(pool) {
                dir("${pwd(tmp: true)}/image-inputs") {
                    deleteDir()
                    try {
                        unstash 'image-inputs'
                        pins = publishedImages()
                    } finally {
                        deleteDir()
                    }
                }
            }
        }
    }
    return pins
}

def saveInputs(def ci, String sha, String parent, Map progress) {
    String job = env.JOB_BASE_NAME
    dir(env.CONTROL_DIR) {
        // Retries and delayed children inherit the original cache publication order.
        if (progress.retryOf) {
            String original = progress.retryOf
            copyArtifacts projectName: '/TGOSKits/Common/tgoskits-ci', selector: specific(original),
                          filter: 'target/jenkins/report/matrix.json,cache-generation-ms', fingerprintArtifacts: false
            writeJSON file: 'retry-checks.json', json: ci.retryEvidence(sha)
            sh 'python3 -B scripts/jenkins/github/github_gate.py --verify-retry'
            currentBuild.description += " · retry #${original}"
        } else if (!parent && !fileExists('cache-generation-ms')) {
            writeFile file: 'cache-generation-ms', text: currentBuild.startTimeInMillis.toString()
        }
        if (job == 'tgoskits-ci') {
            if (!progress.retryOf) {
                ci.optionalTransfer {
                    copyArtifacts projectName: '/TGOSKits/System/tgoskits-maintenance', selector: specific('lastStableBuild'),
                                  filter: 'starry-ready-*.json', optional: true, fingerprintArtifacts: false
                }
            }
            writeFile file: 'ci-source', text: env.CI_SOURCE
            writeFile file: 'ci-branch', text: (env.GIT_CI_BRANCH ?: '') + '\n'
            archiveArtifacts artifacts: ci.controlFiles(), followSymlinks: false
        } else {
            stash name: 'control', includes: ci.controlFiles()
        }
    }
}

def readRows(String agentPool, boolean publish, boolean replay) {
    def rows = []
    def output = sh(returnStdout: true, script: 'python3 "$CONTROL_DIR/scripts/jenkins/planning/plan.py"')
    for (String line : output.readLines()) {
        def parts = line.split('\\t')
        if ((parts.size() != 4 && !(parts.size() == 5 && parts[4] == 'xtask')) ||
            parts[2] != agentPool || !(parts[1] ==~ /[a-z0-9][a-z0-9-]*/)) {
            error 'Invalid matrix record'
        }
        rows << [publish: publish, replay: replay, phase: parts[0], id: parts[1],
                 label: agentPool, minutes: parts[3].toInteger(), xtask: parts.size() == 5]
    }
    if (replay && (rows.size() != 1 || rows[0].phase != env.PLAN_PHASE || rows[0].id != params.CHECK_ID)) {
        error 'Expected exactly one matching archived check'
    }
    return rows
}

def savePlan(def ci, List rows, String parent, boolean publishPlan, Map progress) {
    String job = env.JOB_BASE_NAME
    if (!parent) {
        archiveArtifacts artifacts: 'target/jenkins/report/*.json', followSymlinks: false
        if (publishPlan) {
            def selected = readJSON(file: 'target/jenkins/report/selected-checks.json', returnPojo: true)
            progress.plan = selected.collect { [it.phase, it.id, it.name] }
        }
    }
    if (job != 'tgoskits-ci') {
        stash name: 'matrix', includes: 'target/jenkins/plan/*.json'
        if (rows.any { it.xtask }) {
            boolean ready = ci.optionalTransfer {
                String tool = 'target/jenkins/prepared/tg-xtask'
                copyArtifacts projectName: '/TGOSKits/Common/tgoskits-ci', selector: specific(parent),
                              filter: tool, fingerprintArtifacts: false
                stash name: 'prepared-xtask', includes: tool
            }
            if (!ready) { rows.each { it.xtask = false } }
        }
    }
}

return this
