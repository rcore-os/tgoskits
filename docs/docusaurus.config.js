import {themes as prismThemes} from 'prism-react-renderer';

const routes = {
  docsOverview: '/docs/introduction/overview',
  quickstart: '/docs/quickstart/overview',
  architecture: '/docs/architecture/overview',
  build: '/docs/build/overview',
  arceos: '/docs/quickstart/arceos',
  starryos: '/docs/quickstart/starryos',
  axvisor: '/docs/quickstart/axvisor',
  oss: '/oss',
  components: '/components',
  apps: '/apps',
  agent: '/agent',
  benchmark: '/benchmark',
  blog: '/blog',
  community: '/community/introduction',
  github: 'https://github.com/rcore-os/tgoskits',
};

/** @type {import('@docusaurus/types').Config} */
const config = {
  title: 'TGOSKits',
  tagline: '面向操作系统与虚拟化开发的统一集成工作区 —— ArceOS · StarryOS · Axvisor',
  favicon: 'images/site/favicon.ico',
  url: 'https://rcore-os.cn',
  baseUrl: '/tgoskits/',
  trailingSlash: false,
  organizationName: 'rcore-os',
  projectName: 'tgoskits',
  deploymentBranch: 'gh-pages',
  onBrokenLinks: 'throw',
  markdown: {
    hooks: {
      onBrokenMarkdownLinks: 'throw',
    },
    mermaid: true,
  },
  themes: ['@docusaurus/theme-mermaid'],
  plugins: [
    './plugins/clean-html',
    './plugins/catalog',
    './plugins/benchmark',
    [
      '@docusaurus/plugin-content-docs',
      {
        id: 'community',
        path: 'community',
        routeBasePath: 'community',
        sidebarPath: './sidebars.community.js',
        editUrl: 'https://github.com/rcore-os/tgoskits/tree/main/docs/community',
        showLastUpdateAuthor: true,
        showLastUpdateTime: true,
      },
    ],
  ],
  i18n: {
    defaultLocale: 'zh-Hans',
    locales: ['zh-Hans'],
  },
  presets: [
    [
      'classic',
      {
        docs: {
          path: 'docs',
          routeBasePath: 'docs',
          sidebarPath: './sidebars.docs.js',
          editUrl: 'https://github.com/rcore-os/tgoskits/tree/main/docs',
          showLastUpdateAuthor: true,
          showLastUpdateTime: true,
        },
        blog: {
          path: 'blog',
          routeBasePath: 'blog',
          blogSidebarTitle: 'All posts',
          blogSidebarCount: 'ALL',
          showLastUpdateAuthor: true,
          showLastUpdateTime: true,
          showReadingTime: true,
          feedOptions: {
            type: ['rss', 'atom'],
            xslt: true,
          },
          editUrl: 'https://github.com/rcore-os/tgoskits/tree/main/docs/blog',
          onInlineTags: 'warn',
          onInlineAuthors: 'warn',
          onUntruncatedBlogPosts: 'warn',
        },
        theme: {
          customCss: './src/css/custom.css',
        },
      },
    ],
  ],
  themeConfig: {
    algolia: {
      appId: 'HETXPBD08D',
      apiKey: '12cfa7e19141075aac2d0644cfda70c4',
      // Set this after the first crawler run creates the index.
      indexName: 'tgoskits',
      contextualSearch: true,
      searchPagePath: 'search',
    },
    colorMode: {
      defaultMode: 'light',
      disableSwitch: false,
      respectPrefersColorScheme: true,
    },
    docs: {
      sidebar: {
        hideable: true,
        autoCollapseCategories: true,
      },
    },
    tableOfContents: {
      minHeadingLevel: 2,
      maxHeadingLevel: 4,
    },
    navbar: {
      title: 'TGOSKits',
      logo: {
        alt: 'TGOSKits Logo',
        src: 'images/site/logo.svg',
      },
      items: [
        {to: routes.agent, activeBasePath: 'agent', label: 'Studio', position: 'left'},
        {to: routes.components, activeBasePath: 'components', label: 'Components', position: 'left'},
        {to: routes.oss, activeBasePath: 'oss', label: 'OSs', position: 'left'},
        {to: routes.apps, activeBasePath: 'apps', label: 'Showcase', position: 'left'},
        {
          type: 'docSidebar',
          sidebarId: 'docs',
          position: 'left',
          label: 'Documents',
        },
        {
          to: routes.blog,
          activeBasePath: 'blog',
          label: 'Blog',
          position: 'left',
        },
        {
          to: routes.community,
          activeBasePath: 'community',
          label: 'Community',
          position: 'left',
        },
        {to: routes.benchmark, activeBasePath: 'benchmark', label: 'Benchmarks', position: 'left'},
        {
          href: routes.github,
          position: 'right',
          label: 'GitHub',
        },
      ],
    },
    footer: {
      style: 'dark',
      links: [
        {
          title: '文档',
          items: [
            {label: '项目概览', to: routes.docsOverview},
            {label: '快速开始', to: routes.quickstart},
            {label: 'Studio 快速开始', to: routes.agent},
            {label: '架构设计', to: routes.architecture},
            {label: '构建与运行', to: routes.build},
          ],
        },
        {
          title: '系统',
          items: [
            {label: 'OSs 总览', to: routes.oss},
            {label: 'ArceOS', to: routes.arceos},
            {label: 'StarryOS', to: routes.starryos},
            {label: 'Axvisor', to: routes.axvisor},
          ],
        },
        {
          title: '资源',
          items: [
            {label: 'GitHub 仓库', href: routes.github},
            {label: '构建系统', to: routes.build},
            {label: '架构设计', to: routes.architecture},
            {label: 'Components', to: routes.components},
            {label: 'Showcase', to: routes.apps},
            {label: 'Blog', to: routes.blog},
            {label: 'Community', to: routes.community},
          ],
        },
      ],
      copyright: `Copyright © ${new Date().getFullYear()} TGOSKits Contributors. 基于 Docusaurus 构建。`,
    },
    prism: {
      theme: prismThemes.github,
      darkTheme: prismThemes.dracula,
    },
  },
};

export default config;
