Fixed

- Devin requests that wrote to the prompt cache reported too few input and total tokens and were charged too little. Cache-write tokens now count as input, together with uncached and cache-read tokens. Earlier requests are not charged again.
