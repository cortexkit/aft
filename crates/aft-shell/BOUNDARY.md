# Shell boundaries

The shell owns the spawn plan, helper processes, environment and task output
custody for local secret delivery. Its local-secret `approval::Provider`
interface requests a decision from the daemon using the admitted scope and
verified call-specific sources. It rejects the operation when no provider is
installed. The return value permits delivery only while the authorization
generation and consent runtime are live; the shell
does not implement consent filing, look up rules, or expose material as an
agent-visible result. The shell's Git adapter implements aft-net's `GitApproval`
with a verified executable and the active sandbox plan.
