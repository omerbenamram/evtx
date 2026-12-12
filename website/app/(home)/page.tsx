import Link from 'next/link';
import { basePath } from '@/lib/shared';

const paths = [
  {
    title: 'Command line',
    text: 'For working a case. Give a tool a file and read the JSON, CSV or XML with jq, grep or Timeline Explorer.',
    code: "mft_dump -o csv '$MFT' > mft.csv",
    href: '/docs/cli/mft-dump',
  },
  {
    title: 'Python',
    text: 'For pipelines and notebooks. Wheels for Linux, macOS and Windows, with nothing to compile.',
    code: 'pip install evtx mft',
    href: '/docs/python/evtx',
  },
  {
    title: 'Rust',
    text: 'The parsers themselves, as crates. No unsafe code.',
    code: 'cargo add evtx mft',
    href: '/docs/rust/evtx',
  },
];

const eventLogs = [
  ['Event log', 'Parsed events', 'evtx_dump Security.evtx', '/docs/cli/evtx-dump'],
  ['Raw bytes', 'Recovered events', 'evtx_dump --carve disk.raw', '/docs/guides/deleted-events#no-log-file---carve'],
  ['Disk image', 'Reconstructed logs', 'evtx-recover disk.E01 -o logs', '/docs/guides/deleted-events#recover-logs-from-a-disk-image'],
];

export default function HomePage() {
  return (
    <main className="mx-auto flex w-full max-w-5xl flex-1 flex-col gap-14 px-4 py-16">
      <section className="flex flex-col gap-4">
        <h1 className="text-4xl font-bold tracking-tight sm:text-5xl">
          Read Windows event logs and NTFS metadata, on any OS.
        </h1>
        <p className="max-w-2xl text-lg text-fd-muted-foreground">
          Read a log, search raw bytes for surviving events or reconstruct logs from a disk image.
          Use <code>mft_dump</code> for the <code>$MFT</code>, change journal and other NTFS files.
          The parsers are also available in Python and Rust.
        </p>
        <div className="rounded-xl border bg-fd-card">
          <table className="w-full text-left text-sm" aria-label="Windows event log commands">
            <thead className="text-fd-muted-foreground">
              <tr className="max-sm:grid max-sm:grid-cols-2">
                <th scope="col" className="p-3">What I have</th>
                <th scope="col" className="p-3">What I want</th>
                <th scope="col" className="p-3 max-sm:sr-only">Command</th>
              </tr>
            </thead>
            <tbody>
              {eventLogs.map(([input, goal, command, href]) => (
                <tr key={input} className="border-t max-sm:grid max-sm:grid-cols-2">
                  <td className="p-3">{input}</td>
                  <td className="p-3">
                    <Link href={href} className="underline underline-offset-4">{goal}</Link>
                  </td>
                  <td className="p-3 max-sm:col-span-2 max-sm:pt-0"><code className="select-all">{command}</code></td>
                </tr>
              ))}
            </tbody>
          </table>
        </div>
        <p className="text-sm text-fd-muted-foreground">
          <Link href="/docs/install#disk-image-recovery" className="underline">
            Install <code>evtx-recover</code> from source
          </Link>{' '}
          to read disk images. It is separate from <code>evtx_dump</code>.
        </p>
        <div className="flex flex-wrap gap-3">
          <Link
            href="/docs"
            className="rounded-lg bg-fd-primary px-4 py-2 text-sm font-medium text-fd-primary-foreground"
          >
            Start here
          </Link>
          <Link href="/docs/install" className="rounded-lg border px-4 py-2 text-sm font-medium">
            Install
          </Link>
        </div>
      </section>

      <section className="grid gap-4 md:grid-cols-3">
        {paths.map((path) => (
          <Link
            key={path.title}
            href={path.href}
            className="flex flex-col gap-3 rounded-xl border bg-fd-card p-5 transition-colors hover:bg-fd-accent"
          >
            <h2 className="font-semibold">{path.title}</h2>
            <p className="text-sm text-fd-muted-foreground">{path.text}</p>
            <code className="mt-auto rounded-md bg-fd-muted px-3 py-2 font-mono text-xs">{path.code}</code>
          </Link>
        ))}
      </section>

      <p className="text-sm text-fd-muted-foreground">
        Using an AI agent? Point it at <a href={`${basePath}/llms.txt`} className="underline">
          llms.txt
        </a>: every
        page is also plain markdown.
      </p>
    </main>
  );
}
