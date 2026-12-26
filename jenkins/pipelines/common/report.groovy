def runTest(String command, int minutes) {
    boolean stashTool = env.CI_STASH_XTASK == 'true'
    long started = System.currentTimeMillis()
    long finished = 0
    int status = -1
    int verdict = -1
    boolean publishing = false
    try {
        // Commit the exit code only after the timeout wrapper has completed.
        status = timeout(time: minutes, unit: 'MINUTES') {
            sh(label: "tg-check-${env.CHECK_ID}", returnStatus: true, script: """#!/usr/bin/env bash
set -uo pipefail
(
    set -e
    ${command}
) 2>&1 | tee "\$OUT/test.log" | sed -u "s/^/[tg:\$CHECK_ID] /"
""")
        }
        finished = System.currentTimeMillis()
        if (status != 0) {
            error("Test execution failed for ${env.JOB_KEY} (exit ${status})")
        }
        if (stashTool) {
            publishing = true
            stash name: 'prepared-xtask', includes: 'target/jenkins/prepared/tg-xtask'
            publishing = false
        }
    } finally {
        try {
            long elapsed = (finished ?: System.currentTimeMillis()) - started
            withEnv(["RUN_STATUS=${status}", "XTASK_STASH_FAILED=${publishing}",
                     "DURATION=${elapsed / 1000.0}"]) {
                verdict = sh(returnStatus: true, script: 'python3 "$CONTROL_DIR/scripts/jenkins/runtime/junit.py" "$CONTROL_DIR/record.json"')
            }
            junit testResults: "target/jenkins/${env.JOB_KEY}/report.xml"
        } catch (Exception failure) {
            if (status == 0 && !publishing) { throw failure }
            echo "WARNING: JUnit publication also failed for ${env.JOB_KEY}. Preserving the original failure."
        }
    }
    if (verdict != 0) {
        error("Invalid or unsuccessful test results for ${env.JOB_KEY}")
    }
    return stashTool ? 'prepared-xtask' : null
}

return this
