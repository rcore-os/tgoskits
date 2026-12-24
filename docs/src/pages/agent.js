import React, {useState} from 'react';
import Layout from '@theme/Layout';
import Link from '@docusaurus/Link';
import styles from './agent.module.css';

const prompt = '$studio 运行 Starry Hello World';
export default function AgentPage() {
  const [mode, setMode] = useState('agent');
  const [copied, setCopied] = useState(false);

  async function copyPrompt() {
    try {
      await navigator.clipboard.writeText(prompt);
      setCopied(true);
      window.setTimeout(() => setCopied(false), 1800);
    } catch {
      setCopied(false);
    }
  }

  return (
    <Layout title="AI Agent 使用" description="用一条提示让 AI Agent 配置和运行 TGOSKits。">
      <main className={styles.page}>
        <section className={styles.hero}>
          <p className={styles.eyebrow}>TGOSKits Studio</p>
          <h1>只需一行指令，在任意 Agent 中开始工作</h1>
          <p className={styles.subtitle}>运行系统、调试应用和开发驱动，使用当前工作区的 <code>studio</code> 技能。</p>

          <div className={styles.tabs} role="tablist" aria-label="使用方式">
            <button className={mode === 'manual' ? styles.activeTab : ''} onClick={() => setMode('manual')} role="tab" aria-selected={mode === 'manual'}>手动使用</button>
            <button className={mode === 'agent' ? styles.activeTab : ''} onClick={() => setMode('agent')} role="tab" aria-selected={mode === 'agent'}>通过 AI Agent 使用</button>
          </div>

          {mode === 'agent' ? (
            <div className={styles.panel} role="tabpanel">
              <p className={styles.panelLead}>把示例中的任务换成你的目标。</p>
              <div className={styles.promptBox}>
                <span className={styles.promptLabel}>提示词</span>
                <p>{prompt}</p>
              </div>
              <button className={styles.copyButton} onClick={copyPrompt} type="button">
                <span aria-hidden="true">▣</span>{copied ? '已复制' : '复制提示词'}
              </button>
            </div>
          ) : (
            <div className={styles.panel} role="tabpanel">
              <p className={styles.panelLead}>在 Linux 工作区生成打开命令。</p>
              <div className={styles.commandBox}><code>cargo xtask studio connect --shell bash</code></div>
              <p className={styles.manualNote}>执行输出的命令即可打开浏览器。</p>
            </div>
          )}

          <p className={styles.after}>✅ 配置完成后，重新打开你的 Agent 即可继续使用 <span aria-hidden="true">→</span> <Link to="/docs/quickstart/overview">使用指南</Link> · <Link to="https://github.com/rcore-os/tgoskits">开源地址</Link> · <Link to="/blog">更新日志</Link></p>
        </section>
      </main>
    </Layout>
  );
}
