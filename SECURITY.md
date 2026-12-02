# Security Policy

## Supported versions

Security fixes are made on `main` and shipped in the next release. Only the latest release receives them; upgrade to it before reporting.

| Version          | Supported |
| ---------------- | --------- |
| Latest release   | Yes       |
| Older releases   | No        |

## Reporting a vulnerability

**Please do not report security vulnerabilities through public issues, pull requests or discussions.**

Report them privately through GitHub: open the repository's [Security tab](https://github.com/kemeter/ring/security) and click **Report a vulnerability**.

If you cannot use GitHub, email [security+ring@kemeter.io](mailto:security+ring@kemeter.io).

Include as much as you can:

- the affected version or commit;
- the component involved (API, scheduler, a runtime, the CLI, the dashboard);
- the impact, and the configuration needed to reach it (security level, `[server.admission]` settings, user role or token scopes);
- the steps to reproduce it.

## What to expect

- An acknowledgement of your report within 7 days.
- An assessment, and a fix or mitigation plan, as soon as the issue is confirmed.
- Credit in the advisory and the changelog once the fix is released, unless you prefer to stay anonymous.

Please give us reasonable time to release a fix before disclosing the issue publicly.

## Scope

Ring runs workloads on behalf of its users, so a report is most useful when it crosses a boundary Ring is meant to enforce, for example:

- reaching the host, or another namespace, from a deployment the namespace's security level should refuse;
- acting beyond a user's role or a token's scopes;
- reading secrets, configs or logs without the right to;
- escaping a VM guest's isolation from the host or the other guests.

The following are out of scope: the risks documented as such (a namespace at the `privileged` level, `allow_unisolated_guests = true`, exposing the API without TLS), and vulnerabilities in the container images or VM images you deploy.
