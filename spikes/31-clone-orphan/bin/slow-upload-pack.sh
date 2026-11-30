#!/bin/sh
# git-upload-pack with its output held to about 1 MB/s.
git-upload-pack "$@" | perl -e 'while ($n = sysread STDIN, $b, 65536) { syswrite STDOUT, $b; select undef, undef, undef, $n / 1048576 }'
