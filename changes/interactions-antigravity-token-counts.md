Fixed

- Interactions upstreams: tool-use prompt tokens are counted as input, and usage reported as `total_usage`, or under the names `prompt_tokens`, `completion_tokens`, `thoughtsTokenCount` and `totalTokenCount`, is read, so none of it is missing from the usage record or the charge.
- Antigravity upstreams: a Responses answer or compaction summary whose upstream reports no total is charged its input, tool-use prompt and output, not 0.
- Antigravity upstreams: a buffered Anthropic Messages answer no longer counts cache-read tokens twice, and no longer reports output tokens derived from the total.
