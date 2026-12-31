# The Local AI Engine on a computer without a graphics card

Recorded by its authors on a Linux server without a graphics card, 31 December 2026, from the code of version
0.1.0-alpha.10. The engine's only embedding model there is one for ordinary text, so AFT must keep its own model for code.

- `models-catalog.json`: `models.catalog {"task": "embed", "runnable_here": true}`
- `models-list.json`: `models.list {}`, once the model is downloaded
