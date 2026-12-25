import { createMDX } from 'fumadocs-mdx/next';

const withMDX = createMDX();

/** @type {import('next').NextConfig} */
const config = {
  output: 'export',
  // `docs/install/index.html` in place of `docs/install.html`: GitHub Pages serves a folder
  // with and without the slash.
  trailingSlash: true,
  reactStrictMode: true,
};

export default withMDX(config);
