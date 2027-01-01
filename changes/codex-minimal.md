Fixed

- Reasoning requests use the nearest effort the destination supports, or the model's default when the effort name is unknown.
- Compatible models without declared reasoning levels keep standard effort values, including `none`.
- Native Messages requests keep supported Claude effort values and their manual thinking budgets. Chat requests also normalize nested `reasoning.effort` values, and `auto` uses the destination model's default.
