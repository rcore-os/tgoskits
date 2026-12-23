import React, {useState} from 'react';
import Layout from '@theme/Layout';
import Link from '@docusaurus/Link';
import styles from './agent.module.css';

const prompt = '请使用 hardware-adaptation 技能，在当前 TGOSKits 工作区完成我的硬件或 QEMU 测试目标。先发现可用的已有测例、实验配置和 server，再按需要创建隔离配置，保持现有配置不变。执行过程中更新 Studio 进展并展示日志，完成后返回 Studio 链接、运行引用、终态、失败原因和证据位置。';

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
          <p className={styles.subtitle}>配置、运行和查看硬件测试，都由当前工作区的 <code>hardware-adaptation</code> 技能接管。</p>

          <div className={styles.tabs} role="tablist" aria-label="使用方式">
            <button className={mode === 'manual' ? styles.activeTab : ''} onClick={() => setMode('manual')} role="tab" aria-selected={mode === 'manual'}>手动使用</button>
            <button className={mode === 'agent' ? styles.activeTab : ''} onClick={() => setMode('agent')} role="tab" aria-selected={mode === 'agent'}>通过 AI Agent 使用</button>
          </div>

          {mode === 'agent' ? (
            <div className={styles.panel} role="tabpanel">
              <p className={styles.panelLead}>将下方提示词复制给 Claude Code、Codex、Cursor、Trae 或其他 AI Agent，它会根据当前工作区完成配置和运行。</p>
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
              <p className={styles.panelLead}>在 Linux 工作区运行 Studio，再从页面选择已有测例或创建独立实验。</p>
              <div className={styles.commandBox}><code>cargo xtask studio</code></div>
              <p className={styles.manualNote}>打开终端输出的链接，输入一次性配对码。实体板测试可以为单次运行选择 server。</p>
            </div>
          )}

          <p className={styles.after}>✅ 配置完成后，重新打开你的 Agent 即可继续使用 <span aria-hidden="true">→</span> <Link to="/docs/quickstart/overview">使用指南</Link> · <Link to="https://github.com/rcore-os/tgoskits">开源地址</Link> · <Link to="/blog">更新日志</Link></p>
        </section>
      </main>
    </Layout>
  );
}
