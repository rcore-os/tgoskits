// Optional Job DSL seed. Run at the Jenkins root after the SCM branch is available.
def tree = [
    Common: ['ci', 'preflight', 'workspace'],
    ArceOS: ['arceos'],
    StarryOS: ['starryos', 'starry-apps'],
    AxVisor: ['axvisor', 'axvisor-nightly'],
    Performance: ['benchmarks'],
    System: ['maintenance']
]
folder('TGOSKits')
tree.each { group, names ->
    folder("TGOSKits/${group}")
    names.each { role ->
        pipelineJob("TGOSKits/${group}/tgoskits-${role}") {
            definition {
                cpsScm {
                    scm {
                        git {
                            remote { url('https://github.com/rcore-os/tgoskits.git') }
                            branch('*/jenkins-test')
                        }
                    }
                    scriptPath(role == 'maintenance' ? 'jenkins/pipelines/system/maintenance.groovy' : 'jenkins/pipelines/pipeline.groovy')
                    lightweight(true)
                }
            }
        }
    }
}
