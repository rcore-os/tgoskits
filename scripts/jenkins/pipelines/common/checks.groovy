// One Check per case. The gate consumes stable row data, independent of Markdown.
def checkName(Map row) {
    def names = [static: 'Preflight', workspace: 'Workspace', arceos: 'ArceOS',
                 starry: 'StarryOS', axvisor: 'AxVisor']
    String phase = row.phase
    if (!names[phase] || !(row.id ==~ /[a-z0-9][a-z0-9-]*/)) { error 'Invalid GitHub group' }
    return "${names[phase]} / ${row.id}"
}

// Only retain a numeric ID from Jenkins. Never publish step arguments or API links.
def uniqueNode(String url, String field, String label, boolean replay) {
    def options = [url: url + 'wfapi/describe', httpMode: 'GET',
        quiet: true, consoleLogResponseBody: false, timeout: 4, validResponseCodes: '200']
    if (replay) { options.authentication = 'tgoskits-webhook-jenkins' }
    String response = httpRequest(options).content
    def nodes = readJSON(text: response, returnPojo: true)[field]
    def matches = nodes.findAll { it.name == label }
    if (matches.size() != 1 || !(matches[0].id ==~ /[1-9][0-9]*/)) { return '' }
    return matches[0].id.toString()
}

def stepLog(String buildUrl, Map row, boolean replay = false) {
    try {
        if (!row.logNode) {
            String stageId = uniqueNode(buildUrl, 'stages', row.id, replay)
            if (!stageId) { return '' }
            row.logNode = uniqueNode(buildUrl + "execution/node/${stageId}/", 'stageFlowNodes', "tg-check-${row.id}", replay)
        }
        return row.logNode ? buildUrl + "execution/node/${row.logNode}/log/" : ''
    } catch (InterruptedException stop) {
        throw stop
    } catch (Exception unavailable) {
        return ''
    }
}

// Keep console, step and artifact links identical for initial runs and replays.
def linkedCheck(Map row, String sha, String url, String number, boolean replay = false) {
    def output = checkOutput(row, sha)
    if (!url) { return output }
    def links = ["[Console Output](${url}console)"]
    if (row.note == 'executing' || row.result in ['success', 'failure', 'cancelled', 'timed_out']) {
        String log = stepLog(url, row, replay)
        if (log) { links << "[Logs](${log})" }
    }
    if (row.logArchived) { links << "[test.log](${url}artifact/target/jenkins/checks/${row.id}/test.log)" }
    links << "[Jenkins #${number}](${url})"
    output.summary = links.join(' · ') + '\n\n' + output.summary
    return output
}

def appendPanel(String summary, String title, String body) {
    String panel = "\n\n<details><summary>${title}</summary>\n\n${body}\n\n</details>"
    return summary.length() + panel.length() < 60000 ? summary + panel : summary
}

def checkOutput(Map row, String sha) {
    def labels = [pending: '⏳ Pending', running: '🔄 Running', success: '✅ Passed',
                  failure: '❌ Failed', timed_out: '⏱️ Timed out', cancelled: '⚪ Cancelled']
    String result = row.result ?: 'pending'
    if (!labels[result]) { error 'Invalid check result' }
    String note = row.note ?: '-'
    if (!(note ==~ /[a-zA-Z0-9_.\/,:() ·-]{1,400}/)) { note = '-' }
    boolean failed = result in ['failure', 'timed_out']
    String summary = "**${labels[result]}**"
    if (result == 'pending') {
        summary += ' · Waiting for an executor or test setup'
    } else if (result == 'running') {
        summary += note == 'executing' ? ' · Executing tests' : ' · Preparing workspace'
    } else if (note != '-') {
        summary += " · `${note}`"
    }
    def errors = []
    def context = []
    def details = []
    def stats = []
    def timing = []
    def passed = []
    def sources = []
    boolean diagnostic = failed
    for (String line : (row.diagnostics ?: [])) {
        if (diagnostic && line.length() <= 280 && sources.size() < 12 &&
            line ==~ /@(?:E[0-9]{4}|rustc) (?:[A-Za-z0-9_-]+\/)+[A-Za-z0-9_-]+\.rs:[1-9][0-9]{0,6}/) {
            def parts = line.substring(1).split(' |:')
            int number = parts[2].toInteger()
            sources << "- [`${parts[0]} · ${parts[1]}:${number}`](https://github.com/rcore-os/tgoskits/blob/${sha}/${parts[1]}#L${number})"
            continue
        }
        if (line == '---') { diagnostic = false; continue }
        if (!(line ==~ /[a-zA-Z0-9_.\/,:() ·-]{1,280}/)) { continue }
        if (diagnostic && line ==~ /L[0-9]+ .+/) {
            context << line
        } else if (diagnostic && (line.startsWith('PASS qemu/') || line.startsWith('FAIL qemu/'))) {
            if (line.startsWith('PASS ')) { passed << "- ✅ `${line.substring(5)}`" }
            else { errors << "- ❌ `${line.substring(5)}`" }
        } else if (diagnostic && (line ==~ /(?:[A-Za-z0-9_-]+\/)+[A-Za-z0-9_-]+\.rs:[0-9]+:[0-9]+/ ||
                   line ==~ /(?:tools\/ci|scripts\/jenkins\/tests)\/test_[A-Za-z0-9_]{1,64}\.py:[1-9][0-9]{0,6}/)) {
            def loc = line.tokenize(':')
            sources << "- **Source** [`${line}`](https://github.com/rcore-os/tgoskits/blob/${sha}/${loc[0]}#L${loc[1]})"
        } else if (diagnostic && line == 'cause unconfirmed') {
            errors << '- No public error matched. Check `test.log` in Jenkins.'
        } else {
            if (!diagnostic && line ==~ /(?:queue|checkout|command) [0-9.]+s.*/) {
                timing << line.replace(', ', ' · ')
            } else if (!diagnostic && (line.startsWith('Rust tests - ') || line.startsWith('Packages passed - ') ||
                       line.contains('Clippy checks completed'))) {
                if (!note.contains(line)) { stats << line }
            } else if (!note.contains(line)) {
                (diagnostic ? errors : details) << "- `${line}`"
            }
        }
    }
    if (failed && (errors || sources)) {
        def findings = sources + errors
        summary += '\n\n**Failure details**\n\n' + findings.take(50).join('\n')
        if (findings.size() > 50) { summary += '\n- More details in the Jenkins console.' }
    }
    if (stats) { summary += '\n\n' + stats.take(4).join(' · ') }
    if (timing) { summary += '\n\n**Timing** · ' + timing.take(3).join(' · ') }
    if (context) {
        String count = context.size() == 1 ? '1 line' : "${context.size()} lines"
        if (context.size() > 50) {
            count = "50 of ${count}"
            context = context.take(25) + ['...'] + context.drop(context.size() - 25)
        }
        summary = appendPanel(summary, "Build log · ${count} · filtered", '```text\n' + context.join('\n') + '\n```')
    }
    if (passed) { summary = appendPanel(summary, "Passed cases (${passed.size()})", passed.join('\n')) }
    if (details) { summary = appendPanel(summary, 'Metrics', details.join('\n')) }
    return [summary: summary, data: [[row.id, result, note]]]
}

// Schedule tests independently of GitHub latency. The finalizer also registers
// siblings cancelled before the publisher could reach them.
def runChecks(Map tasks, List rows, Closure update) {
    def ids = [:]
    for (def row : rows) { ids[row.id] = '' }
    try {
        def progress = [done: false]
        parallel tests: {
            try { parallel tasks } finally { progress.done = true }
        }, publish: {
            def started = [:]
            int registrationPasses = 2
            while (!progress.done) {
                for (def row : rows) {
                    if (ids[row.id] == '' && registrationPasses > 0) {
                        try {
                            ids[row.id] = update(row, '', '')
                        } catch (InterruptedException stop) {
                            throw stop
                        } catch (Exception unavailable) {
                            echo "Deferring Check registration for ${row.id}"
                        }
                    }
                    boolean executing = row.note == 'executing' && !started[row.id]
                    if (ids[row.id] && row.result && (row.result != 'running' || executing)) {
                        try {
                            if (row.result == 'running') {
                                update(row, ids[row.id], '')
                                started[row.id] = true
                            } else {
                                update(row, ids[row.id], row.result)
                                ids.remove(row.id)
                            }
                        } catch (InterruptedException stop) {
                            throw stop
                        } catch (Exception unavailable) {
                            echo "Will retry publishing ${row.id}"
                        }
                    }
                }
                registrationPasses--
                if (!progress.done) { sleep time: 5, unit: 'SECONDS' }
            }
        }
    } finally {
        def failed = []
        for (def row : rows) {
            if (!ids.containsKey(row.id)) { continue }
            if (!row.result || row.result == 'running') { row.result = 'cancelled' }
            try {
                retry(3) {
                    if (!ids[row.id]) { ids[row.id] = update(row, '', '') }
                    update(row, ids[row.id], row.result)
                }
            } catch (InterruptedException stop) {
                throw stop
            } catch (Exception unavailable) {
                failed << row.id
            }
        }
        if (failed) { error "Could not publish Checks: ${failed}" }
    }
}

return this
