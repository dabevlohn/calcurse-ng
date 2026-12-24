# rcal notes

- M0/M2: the crate lives in `rcal/`; the reference checkouts stay outside this repository.
- M2: successful mutations are saved immediately; the calcurse explicit-save step is omitted.
- M1: `uid` and `last-modified` stay in the model only; M3 will persist them in a sidecar file.
