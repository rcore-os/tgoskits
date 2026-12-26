def downstream(String job, String path, List inputs) {
    return {
        stage(job) {
            def child = build job: path, parameters: inputs, wait: true, propagate: false
            echo "${job} #${child.number} ${child.result}"
            return [result: child.result, project: child.fullProjectName, number: child.number]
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
    def branches = [:]
    for (String path : groups.keySet()) {
        String job = path.tokenize('/').last()
        String phase = groups[path]
        if (!rows.any { it.phase == phase }) {
            echo "Skipped by CI plan: ${job}"
            continue
        }
        if (phase == 'static') {
            results[job] = downstream(job, path, inputs)()
        } else {
            branches[job] = downstream(job, path, inputs)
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
        results.putAll(parallel(branches))
    } else if (branches) {
        echo "Preflight blocked: ${branches.keySet().join(', ')}"
    }
    // Publish one parent test per downstream job. Individual tests stay on the child.
    if (!results) { error 'Empty controller result' }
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
    stage('CI Result') {
        withReportWorkspace {
            writeFile file: 'jenkins-groups.xml', text: "<testsuite name='groups' tests='${results.size()}' failures='${failures}'>${cases}</testsuite>"
            junit testResults: 'jenkins-groups.xml'
            writeFile file: 'jenkins-children.json', text: '{' + children.join(',') + '}'
            archiveArtifacts artifacts: 'jenkins-children.json'
        }
        if (failures) { error "Required pipelines failed: ${results}" }
    }
}

return this
