Question: Does an `openat` of a non-ASCII name sent in NFC reach a file stored in NFD on this Mac's APFS volume?
Answer: Yes: on this volume (macOS 27.2, temp dir) both the NFC and the NFD spelling open the file stored as NFD, so decoding `caf%C3%A9.md` reaches it however it is stored; only a client on Linux CI would see a difference.

Run: `./run.sh` (python3 -I, a throwaway temp directory; no tree writes). Output is in `out.txt`.

Result: the file was created with the NFD name (`cafe\xcc\x81.md`); `openat(dir_fd, name, O_NOFOLLOW)` found it with the NFC name and with the NFD name. The adapter's walk (`open_pinned`) uses the same call. Not tested: HFS+ or a case-sensitive APFS volume, and Linux (where a name is compared byte for byte, so an NFC request misses an NFD file).

Recommendation: no normalisation in the decoder; document that a client sends the name as the files list gave it (`files.find` and the conversation links return the on-disk spelling).
