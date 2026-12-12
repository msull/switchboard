Question: Where do stdin, stdout and stderr of an app bundle go when it is started with `open`, as Finder starts it?
Answer: All three are `/dev/null`, and the app still inherits the environment of whoever ran `open` (macOS 27.2.1).

# Launch stdio

## Commands

    sh run.sh

`run.sh` builds a throwaway `.app` in a temp folder whose executable is a
shell script that records `lsof -d 0,1,2` for itself and one variable set
by the caller, starts it with
`open -W`, prints the record and removes the folder.

## Output (`out.txt`)

    p88516
    f0
    n/dev/null
    f1
    n/dev/null
    f2
    n/dev/null
    inherited: from-caller

A Finder double-click and a login item were not driven; both start apps
through LaunchServices, as `open` does.

## Recommendation

Do not rely on stderr for anything a user may need to send; write the file.
