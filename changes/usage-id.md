Fixed

- A usage record (`request_id`, `trace_id`) and the per-attempt `cooker: request` lines name a request by the id the access log, the error log files and the request log download use. Both showed a counter that started again after a restart and matched none of those.
