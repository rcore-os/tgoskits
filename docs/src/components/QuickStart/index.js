import React, {useEffect, useRef, useState} from 'react';
import Link from '@docusaurus/Link';
import styles from './styles.module.css';

const checkout = 'git clone https://github.com/rcore-os/tgoskits.git\ncd tgoskits';
const prompt = '$studio 运行 StarryOS';
const command = 'cargo xtask starry defconfig qemu-x86_64\ncargo xtask starry qemu';

export default function QuickStart({children}) {
  const [terminal, setTerminal] = useState(false);

  return (
    <section className={styles.hero} id="hero">
      <div className={styles.inner}>
        <div className={styles.intro}>{children}</div>
        <section className={styles.guide} aria-labelledby="quick-start">
          <header>
            <h2 id="quick-start">快速开始</h2>
            <div role="group" aria-label="运行方式" className={styles.switcher}>
              <button type="button" aria-pressed={!terminal} onClick={() => setTerminal(false)}>智能体</button>
              <button type="button" aria-pressed={terminal} onClick={() => setTerminal(true)}>终端</button>
            </div>
          </header>
          <ol>
            <li>
              <h3>在 Linux 开发机获取源码</h3>
              <CopyBlock label="克隆命令" text={checkout} />
            </li>
            {terminal ? (
              <li>
                <h3>在仓库根目录启动 StarryOS</h3>
                <CopyBlock key="terminal" label="运行命令" text={command} />
              </li>
            ) : (
              <li>
                <h3>用智能体打开仓库，在对话框发送</h3>
                <CopyBlock key="chat" label="提示词" text={prompt} />
              </li>
            )}
            <li>
              <h3>{terminal ? '进入 Shell' : '接管 Shell'}</h3>
              <p>
                {terminal
                  ? <>看到 <code>root@starry:~#</code> 即可操作。下次启动只需执行 <code>cargo xtask starry qemu</code>。</>
                  : <>在浏览器所在电脑的终端执行智能体返回的一行命令。从总览打开运行中的实验，看到 Shell 提示符后点击「接管输入」。</>}
              </p>
            </li>
          </ol>
          <footer>
            <Link to="/docs/quickstart/overview">环境准备</Link>
            <span>{terminal ? 'Rust · QEMU x86_64' : '支持项目技能的智能体 · Rust · QEMU · Node.js'}</span>
          </footer>
        </section>
      </div>
    </section>
  );
}

export function CopyBlock({text, label}) {
  const [status, setStatus] = useState('');
  const code = useRef(null);
  const timeout = useRef(null);
  useEffect(() => () => window.clearTimeout(timeout.current), []);

  async function copy() {
    try {
      await navigator.clipboard.writeText(text);
      setStatus('已复制');
    } catch {
      if (!code.current) return;
      window.getSelection()?.selectAllChildren(code.current);
      setStatus('请手动复制');
    }
    window.clearTimeout(timeout.current);
    timeout.current = window.setTimeout(() => setStatus(''), 2400);
  }

  return (
    <div className={styles.snippet}>
      <code ref={code}>{text}</code>
      <button type="button" aria-label={`复制${label}`} title={`复制${label}`} onClick={copy}>
        <svg width="18" height="18" viewBox="0 0 24 24" aria-hidden="true" fill="none" stroke="currentColor" strokeWidth="1.8" strokeLinecap="round">
          {status === '已复制' ? <path d="m4 12 5 5L20 6" /> : <>
            <rect x="8" y="8" width="13" height="13" rx="2" />
            <path d="M15 5V4a1 1 0 0 0-1-1H5a2 2 0 0 0-2 2v9a1 1 0 0 0 1 1h1" />
          </>}
        </svg>
        <span role="status">{status}</span>
      </button>
    </div>
  );
}
