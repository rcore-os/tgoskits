def execute(List rows, String sha, Closure runRows) {
    def standalone = rows.findAll { it.phase == 'benchmark' }
    def arceos = rows.findAll { it.phase == 'arceos_host' }
    def axvisor = rows.findAll { it.phase in ['axvisor_host', 'axvisor_performance'] }
    def host = rows.findAll { it.phase == 'starry_host' }
    def build = rows.findAll { it.phase == 'starry_build' }
    def starry = rows.findAll { it.phase in ['starry_performance', 'starry_board_performance'] }
    def tasks = [:]
    if (standalone) { tasks.Benchmarks = { runRows(standalone, sha) } }
    if (arceos) { tasks.ArceOS = { runRows(arceos, sha) } }
    if (axvisor) { tasks.AxVisor = { runRows(axvisor, sha) } }
    if (host) { tasks['StarryOS host'] = { runRows(host, sha) } }
    if (build || starry) {
        tasks.StarryOS = {
            runRows(build, sha)
            if (starry) { runRows(starry, sha) }
        }
    }
    if (!tasks) { error 'No benchmark targets enabled' }
    parallel tasks
}

return this
