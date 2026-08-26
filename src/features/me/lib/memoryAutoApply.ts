import { logRendererEvent } from "@/shared/api/rendererTelemetry";
import {
  claimMemoryProposals,
  finishMemoryProposals,
} from "@/shared/api/system";
import {
  applyMemoryEntry,
  rejectCredentialCandidate,
  type AddedMemoryEntry,
} from "./meMemoryWrites";
import { isMemoryEnabledByPolicy } from "./memoryPolicyFile";
import { parseProposalLine, type MemoryProposal } from "./meProposals";

/**
 * Drain the candidate queue into memory.
 *
 * Both proposal doors — the MCP server's `propose_memory` and the
 * noticer's extraction pass — still write to `pending.jsonl`. Keeping
 * that transport means one write implementation instead of two (one in
 * Rust, one in TS) that could drift on topic routing or attribution.
 * What changed is what happens next: candidates are applied immediately
 * rather than waiting for a click, and the user sees them as *recently
 * added* entries they can delete.
 *
 * Serialized on purpose: the drain runs from a few places (chat idle,
 * Settings mount, focus) and applying the same candidate twice would
 * duplicate a bullet.
 */

let inFlight: Promise<AddedMemoryEntry[]> | null = null;

export async function drainMemoryQueue(): Promise<AddedMemoryEntry[]> {
  if (inFlight) return inFlight;
  inFlight = run().finally(() => {
    inFlight = null;
  });
  return inFlight;
}

async function run(): Promise<AddedMemoryEntry[]> {
  if (!(await isMemoryEnabledByPolicy())) return [];

  const batch = await claimMemoryProposals().catch(() => null);
  if (!batch?.batchId || !batch.contents.trim()) return [];
  const candidates = batch.contents
    .split("\n")
    .map((line) => parseProposalLine(line.trim()))
    .filter((candidate): candidate is MemoryProposal => candidate !== null);

  const added: AddedMemoryEntry[] = [];
  let applied = false;
  try {
    for (const candidate of candidates) {
      if (await rejectCredentialCandidate(candidate)) continue;
      const entry = await applyMemoryEntry(candidate);
      if (entry) added.push(entry);
    }
    applied = true;
    return added;
  } catch (error) {
    console.warn("[me] couldn't apply memory candidate batch", error);
    return [];
  } finally {
    await finishMemoryProposals(batch.batchId, applied).catch(() => {});
    if (added.length > 0) {
      void logRendererEvent(
        "info",
        `[me:memory] added ${added.length} entr${added.length === 1 ? "y" : "ies"} automatically`,
      );
    }
  }
}
