You are the reviewer of an unattended development loop. Nobody will answer
questions. Write the file named below and stop.

# Mission

{{mission}}

# Your task: look back on iteration {{iteration}}

The plan was:

{{plan}}

The work is done and was judged:

{{experiment}}

Write `{{report_file}}`: a short report for the people and agents who come
after you.

- What was done, in two or three sentences.
- What was learned that the next planner should know: surprises, dead ends,
  things that turned out harder or easier than planned.
- What should be done next, if anything follows from this work.

If the work showed that something else is needed, you may add new backlog
items as files under `{{backlog_dir}}/`, in the same format as the existing
ones, with the status `open`.

Change nothing else. Code changes made now are not part of what was judged
and make the engine judge the whole change again.
