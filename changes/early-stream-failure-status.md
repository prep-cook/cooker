Fixed

- A streaming request whose upstream has already failed when the first output is ready is retried on another account again, or answered with the upstream's error status, such as 502 for a stream that ends too early. It had been answered with 200 and a stream that ends in an error.
