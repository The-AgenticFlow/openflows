# Human action responses

`GET /api/v1/organizations/{org}/tenants/{tenant}/human-actions/{request}`
shows an action request to a current organization admin. `POST` to the same
path with `/decisions` accepts `{ "action": "...", "rationale": "..." }`.
Browser writes require the normal session CSRF header and cookie. A link in
email identifies a request but conveys no authority.

| Request kind | Allowed response | Effect |
| --- | --- | --- |
| `submit_approval`, `testing_approval` | `approve` | Advice only. It cannot create a GitHub review or satisfy a merge gate. |
| `submit_approval`, `testing_approval` | `reject` | Nexus rechecks the recorded lifecycle identity and applies the human veto through the compare-and-set reducer. |
| `resolve_blocker`, `resume_chat` | `answer`, `cancel` | Durable advice for the tenant Nexus runtime. |
| `recover_worker`, `repair_delivery` | `retry`, `cancel` | Durable advice for the tenant Nexus runtime. |

The Manager rereads the authoritative tenant lifecycle and, for controller
escalations, current ticket status before accepting a response. It checks the
request's phase, version or escalation sequence, revision, review round, head,
PR number, and artifact. One response is stored per request. An identical
replay by the same actor returns the original decision ID; a different response
is a conflict. Responses are tenant scoped, and only a Nexus runtime credential
can read them from `GET /api/v1/runtime/human-actions/decisions?ticket_id=...`.

The PostgreSQL response and Redis lifecycle are separate stores. The accepted
response is durable before Nexus attempts a rejection transition. Nexus uses
the lifecycle version in a compare-and-set call, so a newer head or review
round prevents a delayed rejection from changing that newer candidate.
For a current `answer`, Nexus also sends the bounded text to the ticket's
Forge chat with the decision ID as its message key. It remains readable through
the runtime endpoint if that chat is unavailable.
