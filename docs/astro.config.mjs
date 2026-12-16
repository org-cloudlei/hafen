// @ts-check
import { defineConfig, passthroughImageService } from 'astro/config';
import starlight from '@astrojs/starlight';

// The deploy workflow sets DOCS_SITE and DOCS_BASE from the GitHub Pages configuration, so the
// same build works on <org>.github.io/hafen/ and, once configured, on docs.hafen.dev (PLAN.md 7.5).
const site = process.env.DOCS_SITE || 'https://docs.hafen.dev';
const base = process.env.DOCS_BASE || '/';

const repo = 'https://github.com/org-cloudlei/hafen';

const socialImage = new URL(`${base.replace(/\/$/, '')}/hafen-social.png`, site).href;

export default defineConfig({
  site,
  base,
  // All brand images are exported at their final sizes.
  image: { service: passthroughImageService() },
  integrations: [
    starlight({
      title: 'Hafen',
      logo: { src: './src/assets/hafen.svg' },
      head: [
        { tag: 'meta', attrs: { property: 'og:image', content: socialImage } },
        { tag: 'meta', attrs: { name: 'twitter:card', content: 'summary_large_image' } },
        { tag: 'meta', attrs: { name: 'twitter:image', content: socialImage } },
      ],
      description: 'Open-source containers and Kubernetes on the Mac.',
      social: [{ icon: 'github', label: 'GitHub', href: repo }],
      editLink: { baseUrl: `${repo}/edit/main/docs/` },
      lastUpdated: false,
      sidebar: [
        {
          label: 'Start here',
          items: [
            { label: 'Introduction', slug: 'index' },
            { label: 'Getting started', slug: 'start/getting-started' },
            { label: 'Project status', slug: 'start/status' },
          ],
        },
        {
          label: 'Reference',
          items: [
            { label: 'CLI', slug: 'reference/cli' },
            { label: 'System requirements', slug: 'reference/requirements' },
            { label: 'File sharing', slug: 'reference/file-sharing' },
            { label: 'Networking', slug: 'reference/networking' },
            { label: 'Storage', slug: 'reference/storage' },
          ],
        },
        {
          label: 'Compatibility',
          items: [
            { label: 'Moby test suite', slug: 'compatibility/moby' },
            { label: 'Engine comparison', slug: 'compatibility/mac-results' },
          ],
        },
        {
          label: 'Benchmarks',
          items: [
            { label: 'Mac measurements', slug: 'benchmarks/mac-results' },
            { label: 'Methodology', slug: 'benchmarks/methodology' },
          ],
        },
        {
          label: 'Security',
          items: [{ label: 'Security model', slug: 'security/overview' }],
        },
      ],
    }),
  ],
});
