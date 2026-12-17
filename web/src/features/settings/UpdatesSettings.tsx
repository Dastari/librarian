import { useMutation, useQuery } from "@apollo/client/react";
import { Badge } from "glass-ux/badge";
import { createDataTableColumns, IdentityCell, RelativeTime, TextCell } from "glass-ux/data-table";
import { IconArrowUpCircle, IconHistory } from "@tabler/icons-react";
import { IconExternalLink, IconRefresh } from "glass-ux/icons";
import { Notice } from "glass-ux/notice";
import { RichTextReader } from "glass-ux/rich-text-reader";
import { Segmented } from "glass-ux/segmented";
import { SettingRow } from "glass-ux/setting-row";
import { Switch } from "glass-ux/switch";
import { toast } from "glass-ux/toast";
import { useEffect, useRef, useState, type ReactNode } from "react";

import { Button } from "@/components/ui";
import { LoadedDataTable } from "@/components/ui/LoadedDataTable";
import { requestVerification, VerificationCancelled } from "@/features/auth/protectedAction";
import {
  CancelServerUpgradeDocument,
  CheckForServerUpdateDocument,
  RollbackServerDocument,
  ServerUpdateStatusDocument,
  UpgradeServerDocument,
} from "@/graphql/generated/graphql";
import { useSession } from "@/lib/auth/useSession";
import { glyph } from "@/lib/entities/kinds";
import { formatBytes, parseTimestamp } from "@/lib/format";
import { errorMessage } from "@/lib/graphql/errors";

import {
  buildKindLabel,
  managedModeLabel,
  outcomeLabel,
  shortDigest,
  stageLabel,
  summary,
  upgradeRunning,
  type UpgradeOutcome,
} from "./serverUpdate";
import { SettingsLoadError } from "./SettingsLoadError";
import { SettingsPage, SettingsSection } from "./SettingsSection";
import { useAppSettings } from "./useAppSettings";

const UpgradeIcon = glyph(IconArrowUpCircle, "arrow-up-circle");
const HistoryGlyph = glyph(IconHistory, "history");

const column = createDataTableColumns<UpgradeOutcome>();
const columns = column.columns([
  column.accessor((row) => `${row.fromVersion} → ${row.toVersion}`, {
    id: "versions", header: "Change", width: 16, priority: 1, cardRole: "title",
    cell: ({ row }) => (
      <IdentityCell
        icon={<HistoryGlyph />}
        title={`${row.original.operation === "rollback" ? "Rollback: " : ""}${row.original.fromVersion} → ${row.original.toVersion}`}
        subtitle={row.original.detail ?? undefined}
      />
    ),
  }),
  column.accessor("outcome", {
    header: "Outcome", width: 8, priority: 2,
    cell: ({ row }) => { const outcome = outcomeLabel(row.original.outcome); return <Badge size="sm" marker="dot" tone={outcome.tone}>{outcome.label}</Badge>; },
  }),
  column.accessor("by", { header: "By", width: 8, priority: 3, cell: ({ row }) => <TextCell muted>{row.original.by}</TextCell> }),
  column.accessor("at", { header: "When", width: 9, priority: 2, cell: ({ row }) => <RelativeTime value={parseTimestamp(row.original.at)} /> }),
]);

/** A read-only fact: name left, value right. */
function Fact({ label, value, description, mono }: { label: string; value: ReactNode; description?: ReactNode; mono?: boolean }) {
  return <SettingRow label={label} description={description} control={<span className={mono ? "text-body-sm break-all font-mono text-muted" : "text-body-sm text-muted"}>{value}</span>} />;
}

function ExternalLink({ href, children }: { href: string; children: ReactNode }) {
  return <a className="nav-focus inline-flex items-center gap-1 rounded text-brand hover:underline" href={href} target="_blank" rel="noreferrer noopener">{children}<IconExternalLink size="sm" aria-hidden /></a>;
}

/** When, as words, for a fact row. */
function When({ value }: { value: string | null | undefined }) {
  const date = parseTimestamp(value);
  return date ? <RelativeTime value={date} /> : <>Never</>;
}

/**
 * Settings › Updates: running version, signing trust state, newest verified release on the
 * channel, and admin+2FA-approved managed systemd upgrade and rollback (issues #116 and #117).
 */
export function UpdatesSettings() {
  const { user } = useSession();
  const [polling, setPolling] = useState(false);
  const { data, previousData, loading, error, refetch } = useQuery(ServerUpdateStatusDocument, {
    pollInterval: polling ? 2000 : 0,
    notifyOnNetworkStatusChange: false,
  });
  const status = (data ?? previousData)?.serverUpdateStatus;
  const settings = useAppSettings("updates");
  const [check, { loading: checking }] = useMutation(CheckForServerUpdateDocument);
  const [upgrade, { loading: upgrading }] = useMutation(UpgradeServerDocument);
  const [rollback, { loading: rollingBack }] = useMutation(RollbackServerDocument);
  const [cancelUpgrade, { loading: cancelling }] = useMutation(CancelServerUpgradeDocument);
  // The version an upgrade or rollback started from, so the page reports when the restart completes.
  const changingFrom = useRef<string | null>(null);

  const running = upgradeRunning(status);
  const restarting = status?.progress?.stage === "restarting" || status?.progress?.stage === "backing_up" || status?.progress?.stage === "rolling_back";
  useEffect(() => {
    setPolling(running || changingFrom.current !== null);
  }, [running]);
  useEffect(() => {
    const from = changingFrom.current;
    if (!from || !data?.serverUpdateStatus) return;
    const now = data.serverUpdateStatus;
    if (upgradeRunning(now)) return;
    changingFrom.current = null;
    setPolling(false);
    if (now.currentVersion !== from) toast.success(`Librarian ${now.currentVersion} is running`);
    else if (now.progress?.stage === "cancelled") toast.info(now.progress.message);
    else toast.danger(now.progress?.message ?? now.history[0]?.detail ?? `The change did not take; ${from} is still running`);
  }, [data]);

  const save = async (entries: Record<string, string | boolean>) => {
    try {
      await settings.save(entries);
      await refetch();
    } catch (failure) {
      toast.danger(errorMessage(failure, "Could not save the setting"));
    }
  };

  const checkNow = async () => {
    try {
      const result = (await check()).data?.checkForServerUpdate;
      if (result?.error) toast.danger(result.error);
      else toast.success(result?.status ? summary(result.status) : "Checked");
      await refetch();
    } catch (failure) {
      toast.danger(errorMessage(failure, "Could not check for updates"));
    }
  };

  const latest = status?.latest;
  const startUpgrade = async () => {
    if (!latest || !status || !latest.verified || !latest.manifestSha256) return;
    try {
      const digestPreview = shortDigest(latest.artifactSha256 ?? latest.manifestSha256);
      const verification = await requestVerification({
        action: "UPGRADE_SERVER",
        targetIds: [`${latest.version}@${latest.manifestSha256}`],
        title: `Approve upgrade to Librarian ${latest.version}?`,
        body: `This stages ${latest.assetName ?? `Librarian ${latest.version}`} (signed by ${latest.signingKeyId ?? "pinned key"}${digestPreview ? `, sha256 ${digestPreview}…` : ""}) for the managed systemd updater. The updater independently reverifies the signature and archive, takes an offline backup, switches releases, restarts the service, and health-checks it.`,
        recoveryNote: `Configuration and credentials are preserved. If ${latest.version} fails health checks, ${status.currentVersion} is restored automatically.`,
        confirmLabel: `Upgrade to ${latest.version}`,
      });
      const result = (await upgrade({
        variables: {
          version: latest.version,
          manifestSha256: latest.manifestSha256,
          verification,
        },
      })).data?.upgradeServer;
      if (!result?.success) throw new Error(result?.error ?? "The upgrade did not start");
      changingFrom.current = status.currentVersion;
      setPolling(true);
      toast.info(`Approved managed upgrade to ${latest.version}`);
      await refetch();
    } catch (failure) {
      if (failure instanceof VerificationCancelled) return;
      toast.danger(errorMessage(failure, "Could not start the upgrade"));
    }
  };

  const startRollback = async () => {
    if (!status?.previousVersion) return;
    const target = status.previousVersion;
    try {
      const verification = await requestVerification({
        action: "ROLLBACK_SERVER",
        targetIds: [target],
        title: `Roll back to Librarian ${target}?`,
        body: `The managed systemd updater will stop Librarian ${status.currentVersion}, switch back to the installed previous release ${target}, restart the service, and verify /api/healthz.`,
        recoveryNote: "Configuration and credentials are kept as they are. If a newer release changed the database schema, restore the pre-upgrade backup using the rollback runbook.",
        confirmLabel: `Roll back to ${target}`,
      });
      const result = (await rollback({
        variables: { targetVersion: target, verification },
      })).data?.rollbackServer;
      if (!result?.success) throw new Error(result?.error ?? "The rollback did not start");
      changingFrom.current = status.currentVersion;
      setPolling(true);
      toast.info(`Approved managed rollback to ${target}`);
      await refetch();
    } catch (failure) {
      if (failure instanceof VerificationCancelled) return;
      toast.danger(errorMessage(failure, "Could not start the rollback"));
    }
  };

  const cancelNow = async () => {
    try {
      const result = (await cancelUpgrade()).data?.cancelServerUpgrade;
      if (!result?.success) throw new Error(result?.error ?? "Could not cancel the update");
      toast.info("Cancellation requested");
      await refetch();
    } catch (failure) {
      toast.danger(errorMessage(failure, "Could not cancel the update"));
    }
  };

  // While the managed updater restarts the service the query fails; that is expected.
  const reconnecting = Boolean(error) && changingFrom.current !== null;

  return (
    <SettingsPage>
      <SettingsLoadError error={reconnecting ? undefined : error} retry={() => refetch().catch(() => {})} hasRows={Boolean(status)} />
      <SettingsSection
        title="This server"
        width="readable"
        actions={status?.canRollback && status.previousVersion ? (
          <Button size="sm" variant="secondary" isPending={rollingBack} isDisabled={running} onPress={() => void startRollback()}>
            Roll back to {status.previousVersion}
          </Button>
        ) : undefined}
      >
        <Fact label="Version" value={status ? status.currentVersion : loading ? "…" : "Unknown"} mono />
        <Fact label="Build" value={status ? buildKindLabel(status.buildKind) : "…"} description={status ? status.platform : undefined} />
        <Fact label="Installer" value={status ? managedModeLabel(status.managedMode) : "…"} description={status?.previousVersion ? `Previous installed release available for rollback: ${status.previousVersion}` : undefined} />
        <Fact
          label="Signing trust"
          value={status ? (status.trustConfigured ? <Badge size="sm" tone="success">Pinned ({status.trustKeyIds.join(", ")})</Badge> : <Badge size="sm" tone="danger">Not configured</Badge>) : "…"}
          description={status?.trustConfigured ? "Verified out of band against root-owned Ed25519 keys." : undefined}
        />
        <Fact label="Releases from" value={status ? <ExternalLink href={`https://github.com/${status.repository}/releases`}>{status.repository}</ExternalLink> : "…"} />
        {status && !status.trustConfigured ? (
          <Notice tone="danger" title="Update verification is failing closed">
            {status.trustError ?? "No pinned update signing public keys are provisioned."} Provision a root-owned trust store outside the download channel (see docs/signed-updates.md).
          </Notice>
        ) : null}
      </SettingsSection>

      <SettingsSection
        title="Checking"
        width="readable"
        actions={<Button size="sm" variant="secondary" isPending={checking} isDisabled={!status || running} onPress={() => void checkNow()}><IconRefresh size="md" /> Check now</Button>}
      >
        <SettingRow
          label="Channel"
          description={status?.channelIsDefault
            ? `Stable has plain releases only; Dev adds pre-releases. Not chosen yet, so it follows this server's version (${status.channel === "dev" ? "a pre-release" : "a release"}).`
            : "Stable has plain releases only; Dev adds pre-releases."}
          control={<Segmented
            aria-label="Update channel"
            size="sm"
            collapse="none"
            options={[{ value: "stable", label: "Stable" }, { value: "dev", label: "Dev" }]}
            value={status?.channel === "dev" ? "dev" : "stable"}
            disabled={!status || running}
            onValueChange={(value) => void save({ "updates.channel": value })}
          />}
        />
        <SettingRow
          label="Check automatically"
          description="Check GitHub every 6 hours and notify admins about verified releases. Installs always require explicit admin approval and 2FA."
          control={<Switch aria-label="Check automatically" checked={status?.autoCheck ?? true} disabled={!status} onCheckedChange={(checked) => void save({ "updates.auto_check": checked })} />}
        />
        <Fact
          label="Last checked"
          value={<When value={status?.lastCheckedAt} />}
          description={status?.lastError ? <span className="text-danger">{status.lastError}</span> : status ? summary(status) : undefined}
        />
        {status?.nextCheckAt ? <Fact label="Next check" value={<When value={status.nextCheckAt} />} /> : null}
      </SettingsSection>

      {status ? (
        <SettingsSection
          title={latest ? `Latest verified on ${status.channel === "dev" ? "Dev" : "Stable"}` : "Latest release"}
          width="readable"
          actions={status.canSelfUpgrade && latest?.verified ? (
            <Button size="sm" variant="primary" isPending={upgrading} onPress={() => void startUpgrade()}><UpgradeIcon /> Upgrade to {latest.version}</Button>
          ) : undefined}
        >
          {status.progress ? (
            <Notice
              tone={status.progress.failed ? "danger" : status.progress.stage === "rolled_back" ? "warning" : "info"}
              title={`${stageLabel(status.progress.stage)} ${status.progress.targetVersion}`}
            >
              <div className="flex flex-col gap-2">
                <p>
                  {status.progress.message}
                  {restarting || reconnecting ? " Waiting for the server to come back…" : null}
                </p>
                {status.progress.recoveryHint ? (
                  <p className="text-body-sm text-muted">{status.progress.recoveryHint}</p>
                ) : null}
                {status.canCancel ? (
                  <div>
                    <Button size="sm" variant="secondary" isPending={cancelling} onPress={() => void cancelNow()}>
                      Cancel update
                    </Button>
                  </div>
                ) : null}
              </div>
            </Notice>
          ) : null}

          {latest ? <>
            <Fact
              label={latest.name && latest.name !== latest.tag ? `${latest.version} · ${latest.name}` : latest.version}
              value={<ExternalLink href={latest.url}>Release page</ExternalLink>}
              description={[
                latest.publishedAt ? `Published ${parseTimestamp(latest.publishedAt)?.toLocaleDateString() ?? ""}` : null,
                latest.prerelease ? "pre-release" : null,
                latest.assetName ? `${latest.assetName}${latest.assetSize ? `, ${formatBytes(latest.assetSize)}` : ""}` : null,
                latest.verified ? `Signed (${latest.signingKeyId ?? "pinned key"})` : "unverified",
                shortDigest(latest.artifactSha256) ? `sha256 ${shortDigest(latest.artifactSha256)}…` : null,
                latest.manifestExpiresAt ? `valid until ${parseTimestamp(latest.manifestExpiresAt)?.toLocaleDateString() ?? latest.manifestExpiresAt}` : null,
              ].filter(Boolean).join(" · ")}
            />
            {status.updateAvailable && !status.canSelfUpgrade && status.selfUpgradeBlockedReason && !running ? (
              <Notice tone="warning" title="In-app updates are unavailable on this install">
                {status.selfUpgradeBlockedReason}{status.selfUpgradeInstructions ? ` ${status.selfUpgradeInstructions}` : null}
              </Notice>
            ) : null}
            {latest.notes ? (
              <div className="rounded-[var(--radius-md)] px-1">
                {/* Release notes are Markdown from GitHub: the reader ignores raw HTML, sanitises links and loads no images. */}
                <RichTextReader value={latest.notes} images={false} anchors={false} maxHeight={420} aria-label={`Release notes for ${latest.version}`} />
              </div>
            ) : null}
          </> : (
            <p className="text-label-sm text-muted">
              {!status.trustConfigured
                ? "Releases are hidden until pinned signing keys are provisioned."
                : status.lastCheckedAt
                  ? "No verified release is available on this channel."
                  : "Press Check now to verify the latest signed release from GitHub."}
            </p>
          )}
        </SettingsSection>
      ) : null}

      {status?.tvApp ? (
        <SettingsSection title="Android TV app" width="readable">
          <Fact label={`Latest: ${status.tvApp.version}`} value={<ExternalLink href={status.tvApp.apkUrl ?? status.tvApp.url}>{status.tvApp.apkUrl ? "Download APK" : "Release page"}</ExternalLink>} description="TV apps can read this to offer their own update." />
        </SettingsSection>
      ) : null}

      {status && status.history.length > 0 ? (
        <SettingsSection title="Update history" description="Each managed upgrade takes an offline backup before switching releases and keeps the previous release installed for rollback.">
          <LoadedDataTable<UpgradeOutcome>
            height="auto"
            queryKey={user?.id}
            id={`librarian.${user?.id ?? "session"}.settings.upgrades`}
            label="Update history"
            columns={columns}
            rows={status.history}
            getRowId={(row) => `${row.requestId ?? row.at}-${row.toVersion}-${row.outcome}`}
            getRowLabel={(row) => `${row.fromVersion} to ${row.toVersion}`}
            noun={{ one: "update", other: "updates" }}
            emptyMessage="No updates yet."
          />
        </SettingsSection>
      ) : null}
    </SettingsPage>
  );
}
