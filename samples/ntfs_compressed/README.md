# Parts of compressed NTFS volumes

Each file is a run of clusters from an NTFS volume, starting at the first one of a compressed
log. The number after `c` is the cluster size of the volume. The tests of `--carve` read them.

NTFS compresses a file 16 clusters at a time. The two programs that wrote these files put the
compressed pieces in different places:

| Files | Written by | Next piece starts |
| --- | --- | --- |
| `post-Security_c*.bin`, `issue_201_c4096.bin` | ntfs-3g on Linux | at the next cluster after the piece before |
| `windows_post-Security_c*.bin` | Windows Server 2025, copying a log into a compressed folder | 16 clusters after the start of the piece before |
| `windows_grown_c*.bin` | the Event Log service of Windows Server 2025 | at the next cluster after the piece before, or 16 clusters after its start where the log grew |

- `post-Security_*` and `windows_post-Security_*` hold `samples/post-Security.evtx`, and
  `issue_201_*` holds `samples/issue_201.evtx`.
- `post-Security_c4096_lead1536.bin` starts 1536 bytes before the first cluster, as on a disk
  image whose partition does not start at a cluster boundary.
- `windows_grown_c4096.bin` is a chunk of a log that is fragmented on the volume: seven
  clusters, then the one from another place that holds the rest of the chunk.
- `windows_grown_c512.bin` is a chunk of such a log. One free cluster lies between its first
  compressed piece and its second, and the pieces after that are 16 clusters apart.
- `windows_grown_moved_c512.bin` is a chunk of such a log whose first compressed piece is not
  where the others are. Its other eight pieces come first, 16 clusters apart, then the 16
  clusters of its first piece. A piece of another chunk of the log follows the first piece
  there.

`scripts/make_ntfs_compressed_fixture.sh` makes the ones from Linux.
`scripts/windows/make-compressed-volume.ps1` makes the volumes that the ones from Windows were
cut from.
