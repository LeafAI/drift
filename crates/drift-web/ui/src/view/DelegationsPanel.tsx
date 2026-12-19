import type { SessionDelegationGroup } from "../diff/session-tables";
import { t } from "../strings";

function statusClass(status: string): string {
  switch (status.toLowerCase()) {
    case "completed":
    case "success":
      return "success";
    case "failed":
    case "error":
      return "failed";
    case "in_progress":
    case "running":
      return "running";
    case "cancelled":
    case "canceled":
      return "cancelled";
    default:
      return "pending";
  }
}

export function DelegationsPanel({ groups }: { groups: readonly SessionDelegationGroup[] }) {
  const count = groups.reduce((total, group) => total + group.delegations.length, 0);
  return (
    <div className="cbody delegation-panel">
      <div className="ftoolbar delegation-summary">
        <span className="froot">
          {count} {count === 1 ? "delegation" : "delegations"} · {groups.length} {groups.length === 1 ? "session" : "sessions"}
        </span>
      </div>
      <div className="files delegation-groups" aria-label="Delegations grouped by session">
        {groups.length === 0 ? (
          <div className="hint">{t.noDelegations}</div>
        ) : (
          groups.map((group) => (
            <section
              key={group.sessionId}
              className="delegation-group"
              data-session={group.sessionId}
              aria-label={`Delegations from ${group.sessionTitle}`}
            >
              <header className="delegation-group-header">
                <div className="delegation-session-identity">
                  <span className="delegation-session-eyebrow">Parent session</span>
                  <h3 title={group.sessionTitle}>{group.sessionTitle}</h3>
                  <span className="delegation-session-id" title={group.sessionId}>{group.sessionId}</span>
                </div>
                <span className="delegation-group-count" aria-label={`${group.delegations.length} delegations`}>
                  {group.delegations.length} {group.delegations.length === 1 ? "delegation" : "delegations"}
                </span>
              </header>
              <div className="delegation-table-wrap">
                <table className="delegation-table" aria-label={`Delegations from ${group.sessionTitle}`}>
                  <thead>
                    <tr>
                      <th scope="col">Delegation</th>
                      <th scope="col">Target session</th>
                      <th scope="col">Call status</th>
                    </tr>
                  </thead>
                  <tbody>
                    {group.delegations.map((delegation) => (
                      <tr key={delegation.id}>
                        <td>
                          <span className="delegation-title" title={delegation.prompt ?? delegation.title}>
                            {delegation.prompt ? delegation.prompt.split("\n")[0] : delegation.title}
                          </span>
                          <span className="delegation-call-id" title={delegation.id}>
                            {delegation.title} · {delegation.id}
                          </span>
                        </td>
                        <td>
                          <span className="delegation-target" title={delegation.targetSessionId ?? "No target session"}>
                            {delegation.targetSessionId ?? "—"}
                          </span>
                        </td>
                        <td>
                          <span className={`delegation-status ${statusClass(delegation.status)}`}>
                            {delegation.status.replaceAll("_", " ")}
                          </span>
                        </td>
                      </tr>
                    ))}
                  </tbody>
                </table>
              </div>
            </section>
          ))
        )}
      </div>
    </div>
  );
}
