def runTest(String command, int minutes) {
    long started = System.currentTimeMillis()
    int status = -1
    int verdict = -1
    try {
        timeout(time: minutes, unit: 'MINUTES') {
            status = sh(label: "tg-check-${env.CHECK_ID}", returnStatus: true, script: """#!/usr/bin/env bash
set -uo pipefail
(
    set -e
    ${command}
) 2>&1 | tee "\$OUT/test.log" | sed -u "s/^/[tg:\$CHECK_ID] /"
""")
        }
    } finally {
        withEnv(["RUN_STATUS=${status}",
                 "DURATION=${(System.currentTimeMillis() - started) / 1000.0}"]) {
            verdict = sh(returnStatus: true, script: 'python3 "$CONTROL_DIR/scripts/jenkins/runtime/junit.py" "$CONTROL_DIR/record.json"')
        }
        junit testResults: "target/jenkins/${env.JOB_KEY}/report.xml"
    }
    if (status != 0) {
        error("Test execution failed for ${env.JOB_KEY} (exit ${status})")
    }
    if (verdict != 0) {
        error("Invalid or unsuccessful test results for ${env.JOB_KEY}")
    }
}

return this
