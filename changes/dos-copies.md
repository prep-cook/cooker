Security

- A single request can no longer exhaust memory or hold a worker for a long time through long tool namespaces, colliding tool names, or very many tools, history items, tool results or reasoning items.
- xAI requests whose tool namespace names would repeat to more than 1 MiB over their tools are refused with 400.
- Kimi requests that would copy more than 32 MiB of earlier reasoning into turns without their own are refused with 400.
- Devin requests whose reused tool call IDs would attach more than 32 MiB of images again are refused with 400.
