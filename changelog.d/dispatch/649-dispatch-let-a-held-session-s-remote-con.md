Changed: A held Dispatch session starts under its project, ticket and stage (and lane, for a per-lane stage in a pipeline with several) instead of the operator's name, and an agent operator's `args` take the placeholders a stage prompt has, plus `{stage}`, `{project.name}` and `{issue.ref}`.
Fixed: A Dispatch clone no longer takes its source session's Remote Control name.
Fixed: Under zsh, a session whose name or argument is a single word starting with `=` now launches with it unchanged; before, the word was expanded or the launch failed.
