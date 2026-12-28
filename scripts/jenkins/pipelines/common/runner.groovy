// Loaded once per child from the trusted control snapshot, before any test runs.
// The entry script owns workspace leases, revision pinning and Check publication.
def runRows(def ci, Map plan) {
    List rows = plan.rows
    String sha = plan.sha
    boolean failFast = plan.mode == 'main'
    if (!rows) { error 'No checks selected for this job' }
    def group = failFast ? [:] : null
    def tasks = [:]
    for (def row : rows) {
        tasks[row.id] = checkTask(ci, row, sha, group)
    }
    tasks.failFast = failFast
    if (!rows[0].publish) { parallel tasks; return }
    def publisher = plan.publisher
    publisher.runChecks(tasks, rows) { row, id, result ->
        ci.githubCheck(sha, publisher.checkName(row), [rows: [row], publisher: publisher], id, result)
    }
}

def checkTask(def ci, Map row, String sha, Map group) {
    return {
        try {
            stage(row.id) {
                ci.temporaryNode(row.label, row) {
                    runRow(ci, row, sha, group)
                }
            }
            row.result = 'success'
        } catch (Exception failure) {
            if (group != null && !group.failed) { group.failed = row.id }
            row.result = failure instanceof InterruptedException ? 'cancelled' :
                         row.timedOut ? 'timed_out' : 'failure'
            throw failure
        }
    }
}

def runRow(def ci, Map row, String sha, Map group) {
    row.result = 'running'
    String dirName = "target/jenkins/checks/${row.id}"
    withEnv(["OUT=${pwd()}/${dirName}", "JOB_KEY=checks/${row.id}", "CHECK_ID=${row.id}"]) {
        String step = 'checkout'
        row.note = step
        long checkoutMs
        try {
            long started = System.currentTimeMillis()
            ci.checkoutRevision(sha)
            checkoutMs = System.currentTimeMillis() - started
            step = 'plan restore'
            sh 'test ! -e target && test ! -L target'
            unstash 'matrix'
            step = 'xtask restore'
            if (row.xtask) {
                if (!ci.optionalTransfer({ unstash 'prepared-xtask' })) {
                    dir('target/jenkins/prepared') { deleteDir() }
                }
            } else if (row.phase in ['starry_performance', 'starry_board_performance']) {
                unstash 'prepared-xtask'
            }
            step = 'check setup'
            sh 'mkdir -p "$OUT" && cp "target/jenkins/plan/$CHECK_ID.json" "$CONTROL_DIR/record.json"'
        } catch (InterruptedException stop) {
            throw stop
        } catch (Exception failure) {
            row.note = step + ' failed'
            ci.finishStep(false, "Preparation report for ${row.id}") {
                preparationFailure(row.id, step)
                row.logArchived = true
            }
            throw failure
        }
        boolean completed = false
        try {
            row.note = 'executing'
            withEnv(["CI_CHECKOUT_MS=${checkoutMs}", "CI_CHECKOUT_SHA=${sha}"]) {
                runTest(row, group)
            }
            if (row.id == 'sync-lint' && row.phase == 'static' && params.PARENT_BUILD) {
                ci.optionalTransfer {
                    archiveArtifacts artifacts: 'target/jenkins/prepared/tg-xtask', followSymlinks: false
                }
            }
            completed = true
        } finally {
            ci.finishStep(completed, 'Log archive', row) {
                archiveArtifacts artifacts: "${dirName}/*.*", allowEmptyArchive: true, followSymlinks: false
                if (row.publish) { row.logArchived = fileExists("${dirName}/test.log") }
            }
        }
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
            junit skipPublishingChecks: true, testResults: "${folder}/report.xml"
        } finally {
            archiveArtifacts artifacts: "${folder}/report.xml,${folder}/test.log", followSymlinks: false
        }
    }
}

def runTest(Map row, Map group) {
    String command = 'python3 "$CONTROL_DIR/scripts/jenkins/runtime/run_check.py" "$CONTROL_DIR/record.json"'
    boolean stashTool = row.phase == 'starry_build'
    long started = System.currentTimeMillis()
    long finished = 0
    int status = -1
    int verdict = -1
    String stoppedBy = ''
    boolean publishing = false
    try {
        // Reserve exit 124 for the command deadline. A normal exit 124 is a
        // test failure. Jenkins still bounds a stuck agent and handles cancellation.
        status = timeout(time: row.minutes + 11, unit: 'MINUTES') {
            sh(label: "tg-check-${env.CHECK_ID}", returnStatus: true, script: """#!/usr/bin/env bash
set -uo pipefail
{
    # A cold host may need to fetch the planned digest before a short check.
    if ! timeout --kill-after=30s 10m python3 "\$CONTROL_DIR/scripts/jenkins/runtime/docker_run.py" --prepare-image; then
        echo "Docker image preparation failed" >&2
        exit 125
    fi
    timeout --kill-after=30s ${row.minutes}m bash -c '
        "\$@"
        rc=\$?
        if [[ \$rc == 124 ]]; then exit 1; fi
        exit "\$rc"
    ' check ${command}
} 2>&1 | tee "\$OUT/test.log"
""")
        }
        finished = System.currentTimeMillis()
        if (status == 124) {
            row.timedOut = true
            error("Test timed out for ${env.JOB_KEY} after ${row.minutes} minutes")
        }
        if (status != 0) {
            error("Test execution failed for ${env.JOB_KEY} (exit ${status})")
        }
        if (stashTool) {
            publishing = true
            stash name: 'prepared-xtask', includes: 'target/jenkins/prepared/tg-xtask'
            publishing = false
        }
    } catch (InterruptedException stop) {
        stoppedBy = group?.failed ?: ''
        throw stop
    } finally {
        try {
            long elapsed = (finished ?: System.currentTimeMillis()) - started
            row.note = "${(long)(elapsed / 1000.0)}s"
            if (status > 0) { row.note += " · exit ${status}" }
            if (publishing) { row.note += ' · xtask stash failed' }
            if (stoppedBy) { row.note += " · stopped after ${stoppedBy}" }
            withEnv(["RUN_STATUS=${status}", "STOPPED_BY=${stoppedBy}", "XTASK_STASH_FAILED=${publishing}",
                     "PUBLIC_CHECK=${row.publish || row.replay}", "REPLAY_CHECK=${row.replay ?: false}",
                     "DURATION=${elapsed / 1000.0}"]) {
                verdict = sh(returnStatus: true, script: 'python3 "$CONTROL_DIR/scripts/jenkins/reports/junit.py" "$CONTROL_DIR/record.json"')
            }
            if (row.publish) {
                dir(env.CONTROL_DIR) {
                    if (fileExists('check-note')) {
                        def lines = readFile(file: 'check-note', encoding: 'UTF-8').readLines()
                        if (lines && lines[0] != '-' && lines[0] ==~ /[a-zA-Z0-9_.\/,:() ·-]{1,280}/) {
                            row.note += ' · ' + lines[0]
                        }
                        row.diagnostics = lines.drop(1).take(180)
                    }
                }
            }
            junit skipPublishingChecks: true, testResults: "target/jenkins/${env.JOB_KEY}/report.xml"
        } catch (Exception failure) {
            if (status == 0 && !publishing) {
                if (!(failure instanceof InterruptedException)) { row.note = 'JUnit publication failed' }
                throw failure
            }
            echo "WARNING: JUnit publication also failed for ${env.JOB_KEY}. Preserving the original failure."
        }
    }
    if (verdict != 0) {
        error("Invalid or unsuccessful test results for ${env.JOB_KEY}")
    }
}

return this
