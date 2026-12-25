Fixed

- Send Jev model-router judgments to System One, not Chat Completions. Use the registered upstream model name and retain fractional difficulty scores. Jev judgments do not debit the caller; the answer's reported usage still does.
- Apply global provider exclusions before choosing the judge protocol. Skip cooled Jev credentials and emit one operator warning if a live request falls back to request signals after native grading fails.
