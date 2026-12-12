Question: Can the error text of a failed `tmux source-file -` spawn repeat a `new-session -e` value?
Answer: Not on stderr, which is all the app keeps; only a value parsed as a command name is echoed, and on stdout (tmux 3.8, the cases below).

# tmux spawn errors

## Commands

    sh run.sh

A private server on a `switchboard-test-s` socket in a temp folder; each
case pipes one line to `start-server \; source-file -` and searches both
streams for the sentinel value.

## Output (`out.txt`)

    duplicate session: exit 1, stderr has the value: no | duplicate session: keep
    duplicate session: exit 1, stdout has the value: no | 
    unknown flag: exit 1, stderr has the value: no | 
    unknown flag: exit 1, stdout has the value: no | -:1: command new-session: unknown flag -Z
    missing cwd: exit 0, stderr has the value: no | 
    missing cwd: exit 0, stdout has the value: no | 
    unclosed quote: exit 0, stderr has the value: no | 
    unclosed quote: exit 0, stdout has the value: no | 
    stray brace: exit 1, stderr has the value: no | 
    stray brace: exit 1, stdout has the value: no | -:1: syntax error
    bad -x: exit 1, stderr has the value: no | width invalid
    bad -x: exit 1, stdout has the value: no | 
    value as command: exit 1, stderr has the value: no | 
    value as command: exit 1, stdout has the value: yes | -:1: unknown command: SENTINEL-VALUE
    too long: exit 0, stderr has the value: no | 
    too long: exit 0, stdout has the value: no | 

## Recommendation

The spawn failure line may be written to the log file: `run_with_stdin`
returns stderr only. It should keep doing so; stdout can echo script text.
