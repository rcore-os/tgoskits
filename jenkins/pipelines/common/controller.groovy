def downstream(String job, String path, List inputs, Map results) {
    return {
        stage(job) {
            def child = build job: path, parameters: inputs, wait: true, propagate: false
            results[job] = [result: child.result, project: child.fullProjectName, number: child.number]
            echo "${job} #${child.number} ${child.result}"
        }
    }
}

def execute(List rows, String sha, Map groups, String event, Closure withReportWorkspace) {
    for (def row : rows) {
        if (!groups.containsValue(row.phase)) { error "Unknown CI phase: ${row.phase}" }
    }
    def inputs = [
        string(name: 'EXPECTED_SHA', value: sha),
        string(name: 'PARENT_BUILD', value: env.BUILD_NUMBER),
        string(name: 'REQUEST_ID', value: params.REQUEST_ID ?: env.BUILD_TAG),
        string(name: 'TEST_SCOPE', value: params.TEST_SCOPE ?: 'ci'),
        string(name: 'CI_EVENT', value: event),
        string(name: 'SINCE_REF', value: params.SINCE_REF ?: ''),
        string(name: 'BASE_REF', value: params.BASE_REF ?: ''),
        string(name: 'CI_REF', value: params.CI_REF ?: '')
    ]
    def results = [:]
    try {
        dispatch(rows, groups, inputs, results, withReportWorkspace)
    } catch (Exception stopped) {
        // Keep the original interruption or scheduling error, even if no agent is free.
        try {
            timeout(time: 1, unit: 'MINUTES') {
                publishResults(results, true, withReportWorkspace)
            }
        } catch (InterruptedException reportStop) {
            echo 'Partial CI report interrupted or timed out. Preserving the original build outcome.'
        } catch (Exception unavailable) {
            echo 'Partial CI report unavailable'
        }
        throw stopped
    }
    if (!results) { error 'Empty controller result' }
    publishResults(results, false, withReportWorkspace)
    if (results.values().any { it.result != 'SUCCESS' }) {
        error "Required pipelines failed: ${results}"
    }
}

def dispatch(List rows, Map groups, List inputs, Map results, Closure withReportWorkspace) {
    def branches = [:]
    for (String path : groups.keySet()) {
        String job = path.tokenize('/').last()
        String phase = groups[path]
        if (!rows.any { it.phase == phase }) {
            echo "Skipped by CI plan: ${job}"
            continue
        }
        if (phase == 'static') {
            downstream(job, path, inputs, results)()
        } else {
            branches[job] = downstream(job, path, inputs, results)
        }
    }
    if (!results.values().any { it.result != 'SUCCESS' } && branches) {
        if (rows.any { it.phase == 'static' && it.id == 'sync-lint' }) {
            // Publish only this controller's successful Preflight artifact, alongside its plan.
            String sourceBuild = results['tgoskits-preflight'].number.toString()
            withReportWorkspace {
                String tool = 'target/jenkins/prepared/tg-xtask'
                try {
                    copyArtifacts projectName: 'tgoskits-preflight', selector: specific(sourceBuild),
                                  filter: tool, fingerprintArtifacts: false
                    archiveArtifacts artifacts: tool, followSymlinks: false
                } catch (InterruptedException stop) {
                    throw stop
                } catch (Exception unavailable) {
                    echo 'Preflight tool unavailable. Downstream checks will use cargo xtask.'
                }
            }
        }
        parallel(branches)
    } else if (branches) {
        echo "Preflight blocked: ${branches.keySet().join(', ')}"
    }
}

def publishResults(Map results, boolean incomplete, Closure withReportWorkspace) {
    int failures = 0
    def children = []
    String cases = ''
    for (String job : results.keySet()) {
        cases += "<testcase classname='jenkins' name='${job}'>"
        def child = results[job]
        if (!(child.project ==~ /TGOSKits\/[A-Za-z]+\/tgoskits-[a-z-]+/)) {
            error "Unexpected child job: ${child.project}"
        }
        children << "\"${child.project}\": ${child.number}"
        if (child.result != 'SUCCESS') {
            failures++
            cases += "<failure message='${child.result}'/>"
        }
        cases += '</testcase>'
    }
    if (incomplete) {
        failures++
        cases += "<testcase classname='jenkins' name='controller'><failure message='Incomplete child results'/></testcase>"
    }
    stage('CI Result') {
        withReportWorkspace {
            writeFile file: 'jenkins-children.json', text: '{' + children.join(',') + '}'
            archiveArtifacts artifacts: 'jenkins-children.json'
            writeFile file: 'jenkins-groups.xml', text: "<testsuite name='groups' tests='${results.size() + (incomplete ? 1 : 0)}' failures='${failures}'>${cases}</testsuite>"
            junit testResults: 'jenkins-groups.xml'
        }
    }
}

return this
