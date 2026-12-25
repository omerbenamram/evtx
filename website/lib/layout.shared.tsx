import type { BaseLayoutProps } from 'fumadocs-ui/layouts/shared';
import { appName, docsRoute, siteUrl } from './shared';

const repos = ['evtx', 'mft', 'pyevtx-rs', 'pymft-rs'];

export function baseOptions(): BaseLayoutProps {
  return {
    nav: {
      title: appName,
      // The front page of the address is the log viewer, which is not part of this site.
      url: docsRoute,
    },
    links: [
      { text: 'Log viewer', url: `${siteUrl}/`, external: true },
      ...repos.map((repo) => ({
        text: repo,
        url: `https://github.com/omerbenamram/${repo}`,
        secondary: true,
      })),
    ],
  };
}
