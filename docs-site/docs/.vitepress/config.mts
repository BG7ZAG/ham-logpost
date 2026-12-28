import { defineConfig } from 'vitepress'

const base = process.env.DOCS_BASE || '/ham-logpost/'

export default defineConfig({
  lang: 'zh-CN',
  title: 'HamLogPost',
  titleTemplate: ':title | 日志驿站',
  description: 'HamLogPost（日志驿站）——面向业余无线电爱好者的本机 UDP 日志汇聚与实时推送工具',
  base,
  head: [
    ['link', { rel: 'icon', href: `${base}logo.png` }],
    ['meta', { name: 'theme-color', content: '#0369a1' }],
  ],
  themeConfig: {
    outline: { label: '本页目录', level: [2, 3] },
    docFooter: { prev: '上一页', next: '下一页' },
    returnToTopLabel: '返回顶部',
    darkModeSwitchLabel: '外观',
    sidebarMenuLabel: '菜单',
    nav: [
      { text: '首页', link: '/' },
      { text: '使用指南', link: '/guide/getting-started' },
      { text: 'UDP 接入', link: '/guide/udp' },
      { text: '推送与插件', link: '/guide/plugins' },
      { text: '发布说明', link: '/release-notes/' },
      {
        text: 'GitHub',
        link: 'https://github.com/BG7ZAG/ham-logpost',
      },
    ],
    sidebar: {
      '/guide/': [
        {
          text: '使用指南',
          items: [
            { text: '快速开始', link: '/guide/getting-started' },
            { text: 'UDP 接入与端口', link: '/guide/udp' },
            { text: '推送与插件', link: '/guide/plugins' },
            { text: '导入导出与备份', link: '/guide/export-backup' },
            { text: 'Beta 测试须知', link: '/guide/beta-testing' },
          ],
        },
        {
          text: '参考',
          items: [
            { text: '系统架构', link: '/reference/architecture' },
            { text: '数据库与迁移', link: '/reference/database' },
            { text: '插件 API', link: '/reference/plugin-api' },
          ],
        },
      ],
      '/release-notes/': [
        {
          text: '发布说明',
          items: [
            { text: 'v0.1.0-beta.3', link: '/release-notes/v0.1.0-beta.3' },
            { text: 'v0.1.0-beta.2', link: '/release-notes/v0.1.0-beta.2' },
            { text: 'v0.1.0-beta.1', link: '/release-notes/v0.1.0-beta.1' },
          ],
        },
      ],
      '/reference/': [
        {
          text: '参考文档',
          items: [
            { text: '系统架构', link: '/reference/architecture' },
            { text: '数据库与迁移', link: '/reference/database' },
            { text: '插件 API', link: '/reference/plugin-api' },
          ],
        },
        {
          text: '使用指南',
          items: [
            { text: '快速开始', link: '/guide/getting-started' },
            { text: 'UDP 接入与端口', link: '/guide/udp' },
            { text: '推送与插件', link: '/guide/plugins' },
            { text: '导入导出与备份', link: '/guide/export-backup' },
          ],
        },
      ],
    },
    socialLinks: [{ icon: 'github', link: 'https://github.com/BG7ZAG/ham-logpost' }],
    footer: {
      message: 'HamLogPost（日志驿站） · 以 MIT OR Apache-2.0 双协议开源',
      copyright: 'Copyright © 2026 HamLogPost Contributors',
    },
  },
})
