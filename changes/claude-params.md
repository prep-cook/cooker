Fixed

- Claude Messages requests omit unavailable tuning controls and adapt thinking to the upstream model. They preserve supported effort settings and treat null Chat sampling controls as unset.
- Refusals name unsupported output parameters in the client API's error format.
