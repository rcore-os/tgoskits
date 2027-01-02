// Optional Job DSL seed. Run at the Jenkins root after the SCM branch is available.
def systemBranch = binding.hasVariable('TGOSKITS_BRANCH') ? TGOSKITS_BRANCH : GIT_BRANCH.replaceFirst('^origin/', '')
assert systemBranch
def tree = [
    Common: ['ci', 'preflight', 'workspace'],
    ArceOS: ['arceos'],
    StarryOS: ['starryos', 'starry-apps'],
    AxVisor: ['axvisor', 'axvisor-nightly'],
    Performance: ['benchmarks'],
    System: ['maintenance', 'atomgit-dispatch', 'atomgit-poll']
]
folder('TGOSKits')
tree.each { group, names ->
    folder("TGOSKits/${group}")
    names.each { role ->
        pipelineJob("TGOSKits/${group}/tgoskits-${role}") {
            definition {
                if (group != 'System') {
                    cps {
                        script(readFileFromWorkspace('scripts/jenkins/pipelines/bootstrap.groovy'))
                        sandbox()
                    }
                } else {
                    cpsScm {
                        scm {
                            git {
                                remote { url(role.startsWith('atomgit-') ? 'https://gitcode.com/rcore-os/tgoskits.git' :
                                             'https://github.com/rcore-os/tgoskits.git') }
                                branch("*/${systemBranch}")
                            }
                        }
                        scriptPath(role.startsWith('atomgit-') ? 'scripts/jenkins/pipelines/system/atomgit.groovy' :
                                   'scripts/jenkins/pipelines/system/maintenance.groovy')
                        lightweight(true)
                    }
                }
            }
        }
    }
}
