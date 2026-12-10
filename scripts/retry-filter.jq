# Which jobs of a failed run the retry workflow should look at.
#
# Kept in a file rather than inline because it has to be *testable*: the workflow
# that uses it cannot test its own selector, and a filter that silently matches
# nothing is indistinguishable from "there was nothing to retry". That is exactly
# how run 48535469123 left `main` red — the selector named the literal `Test` and
# `Coverage`, while the job the runner cancelled was called
# `Test (macOS plist carrier)`.
#
# Two categories, and they are not the same rule:
#
#   - a **failed** test job (`Test`, `Test (Windows runtime)`,
#     `Test (macOS plist carrier)`, `Coverage`): worth a retry only if the log
#     turns out to show a cut-off, which the caller decides from the job log;
#   - a **cancelled** job of any name: GitHub reserves that conclusion for a job it
#     stopped, never for a step that returned non-zero, so no log reading is needed
#     to know it was infrastructure.
#
# A job that merely starts with the letters (`Testflight Upload`) is not a test
# job, hence the space-or-end boundary.
#
# Input is the `/actions/runs/{id}/jobs` payload; output is `"<id> <name>"` lines.
.jobs[]
| select(
    ((.name | test("^(Test|Coverage)( |$)")) and .conclusion == "failure")
    or .conclusion == "cancelled"
  )
| "\(.id) \(.name)"
