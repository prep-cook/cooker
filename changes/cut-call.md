Fixed

- An answer that reaches its output limit inside a function call keeps its text, the partial call and the reported usage, also from Claude, which then never closes the call.
- A conversation goes on after such an answer, also when the client sends the unfinished call back.
