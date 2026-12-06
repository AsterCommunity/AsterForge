"""The error-type conventions guard (#307) behind `scripts/ci/check-error-types.py`.

- `model`: the rules, the names they match and the records the scan produces;
- `items`: struct and enum items, their fields and `#[error(...)]` texts, from the syntax tree;
- `rules`: the findings in one file;
- `repository`: the tracked files to scan and the exception check.
"""
