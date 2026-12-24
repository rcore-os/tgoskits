import React from 'react';
import Layout from '@theme/Layout';
import Link from '@docusaurus/Link';
import useBrokenLinks from '@docusaurus/useBrokenLinks';
import QuickStart, {CopyBlock} from '../components/QuickStart';
import layout from '../components/layout/page.module.css';
import consoleImage from '../../../tools/hardware-kit/web-console.png';
import styles from './agent.module.css';

const remoteShells = [
  {system: 'Linux', shell: 'bash'},
  {system: 'macOS', shell: 'zsh'},
  {system: 'Windows', shell: 'powershell'},
];

const examples = [
  {
    goal: '自己控制启停',
    prompt: '$studio 配置 Starry Hello World',
    result: '智能体只准备实验。打开「实验」点击「运行」，示例结束后可再次启动。',
  },
  {
    goal: '接管交互式系统',
    prompt: '$studio 启动 StarryOS，让我操作 Shell',
    result: '在「控制台」点击「接管输入」，用完后点击「交还控制」。',
  },
  {
    goal: '跟进驱动开发',
    prompt: '$studio 开发 RK3588 网卡驱动',
    result: '在「开发计划」查看进度与测试结果。连接可用板卡后，可在控制台旁观启动和调试。',
  },
];

export default function AgentPage() {
  return (
    <Layout title="Studio 快速开始" description="在 QEMU 中运行 Starry Hello World，打开 TGOS Studio 查看实验、设备和开发进度。">
      <main>
        <QuickStart>
          <h1>TGOS Studio</h1>
          <p>从 Starry Hello World 开始。在浏览器里启动实验、查看运行记录，或接管 QEMU 和开发板的控制台。</p>
          <div className={layout.actions}>
            <Link className={layout.primaryButton} to="#tasks">更多任务</Link>
            <Link className={layout.secondaryButton} to="#connect">手动连接</Link>
          </div>
        </QuickStart>
        <GuideSection id="tasks">
          <div>
            <h2>换一个任务</h2>
            {examples.map(({goal, prompt, result}) => (
              <div key={goal} className={styles.task}>
                <h3>{goal}</h3>
                <CopyBlock text={prompt} label={goal + '提示词'} />
                <p>{result}</p>
              </div>
            ))}
          </div>
          <figure>
            <a href={consoleImage} target="_blank" rel="noreferrer">
              <img src={consoleImage} width="1440" height="960" loading="lazy" alt="查看完整截图，StarryOS 计算器与串口都显示 7 × 8 = 56" />
            </a>
            <figcaption>StarryOS 在 QEMU 中运行 Qt 计算器。显示器和 Shell 可切换、分屏或全屏。</figcaption>
          </figure>
        </GuideSection>
        <GuideSection id="connect">
          <div>
            <h2>手动连接 Studio</h2>
            <p>在 Linux 开发机的仓库根目录生成连接命令。首次安装需要 <Link to="/docs/quickstart/overview">Rust 工具链</Link>、Python 3、Node.js（推荐 24）和 npm。</p>
            <p>选择与浏览器所在电脑匹配的命令。远程连接时，将 <code>dev-box</code> 换成能从那台电脑登录开发机的 SSH 目标。</p>
            <p>在浏览器所在电脑的终端执行输出的一行命令。远程访问时保持终端打开。连接后可自由浏览工作台，启动实验需在「实验」中点击「运行」。</p>
            <Link to="https://github.com/rcore-os/tgoskits/blob/dev/tools/hardware-kit/README.md">创建实验与管理工作台 →</Link>
          </div>
          <div>
            <h3>本机 Linux</h3>
            <CopyBlock label="本机连接命令" text="cargo xtask studio connect --shell bash" />
            {remoteShells.map(({system, shell}) => (
              <div key={shell} className={styles.remote}>
                <h3>远程 · {system}</h3>
                <CopyBlock label={shell + ' 远程连接命令'} text={`cargo xtask studio connect --shell ${shell} --ssh dev-box`} />
              </div>
            ))}
          </div>
        </GuideSection>
      </main>
    </Layout>
  );
}

function GuideSection({id, children}) {
  useBrokenLinks().collectAnchor(id);
  return <section id={id} className={styles.section}>{children}</section>;
}
