import { createGetUrl } from 'fumadocs-core/source';

export const appName = 'DFIR Parsers';
export const appDescription =
  'Parsers for Windows event logs (.evtx) and NTFS metadata ($MFT, $UsnJrnl, $LogFile and more), as command-line tools, Python packages and Rust crates.';

// Where the site is served from. Links in llms.txt and the markdown pages are absolute, as an
// agent reads those files outside the site.
export const siteUrl = 'https://dfir.omerba.dev';

export const docsRoute = '/docs';
export const editUrlBase = 'https://github.com/omerbenamram/evtx/blob/master/website/content/docs';

// `/llms.mdx/docs/<slugs>/content.md` and `/og/docs/<slugs>/image.png`.
function pageFileUrl(route: string, file: string) {
  const getUrl = createGetUrl(route);
  return (page: { slugs: string[]; locale?: string }) => {
    const segments = [...page.slugs, file];
    return { segments, url: getUrl(segments, page.locale) };
  };
}

export const getPageMarkdownUrl = pageFileUrl('/llms.mdx/docs', 'content.md');
export const getPageImageUrl = pageFileUrl('/og/docs', 'image.png');
