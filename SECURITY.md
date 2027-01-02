# Security policy

## Reporting a vulnerability

Report suspected vulnerabilities privately through GitHub private vulnerability reporting (Security tab, "Report a
vulnerability") or by email to info@franshub.io, not in public issues or pull requests. Include the affected version, a
description, and steps to reproduce. You will get an answer within five working days.

## Principles

- The control plane is separate from the mock traffic and always requires authentication.
- The control plane is closed by default; anything that widens access to it is an explicit setting.
- Mock definitions are data, never code: no scripting engines, no file or environment access from templates.
- Outgoing traffic follows one egress policy.
- Secrets are masked wherever requests are recorded.
- Every change through the control plane is audited.
- Dependencies are kept current and checked against published advisories.
