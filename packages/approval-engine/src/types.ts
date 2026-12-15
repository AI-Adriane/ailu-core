export {
  APPROVAL_STATUSES,
  type ApprovalId,
  type ApprovalRequest,
  type ApprovalStatus
} from "@ailu-ai/graph-core";

export type ApprovalDecision = { approved: true } | { approved: false; reason: string };
