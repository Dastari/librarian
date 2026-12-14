import { LoadedDataTable } from "@/components/ui/LoadedDataTable";
import { CopyButton, copyText } from "glass-ux/copy-button";
import { useMutation } from "@apollo/client/react";
import { Surface } from "glass-ux/surface";
import { toast } from "glass-ux/toast";
import { zodResolver } from "@hookform/resolvers/zod";
import { defineActions } from "glass-ux/actions";
import { Badge } from "glass-ux/badge";
import { createDataTableColumns, RelativeTime, TextCell } from "glass-ux/data-table";
import { IconPlus, IconTrash } from "glass-ux/icons";
import { MeterCell } from "glass-ux/meter-cell";
import { useCallback, useMemo, useState } from "react";
import { useForm } from "react-hook-form";
import { z } from "zod";

import { Button, Dialog, FieldGroup, FormNumberField, FormSelectField } from "@/components/ui";
import {
  CreateInviteLinkDocument,
  EntityInviteTokenDeleteDocument,
  EntityInviteTokenListDocument,
  EntityUserListDocument,
  type InviteTokenFieldsFragment,
  type UserFieldsFragment,
} from "@/graphql/generated/graphql";
import { useSession } from "@/lib/auth/useSession";
import { formatDateTime, parseTimestamp } from "@/lib/format";
import { assertSuccess, errorMessage } from "@/lib/graphql/errors";

import { TableBulkActions } from "@/components/ui/TableBulkActions";
import { UserIdentity } from "@/features/users/UserIdentity";
import { UserSettingsDialog } from "@/features/users/UserSettingsDialog";
import { useUserActions, type UserSettingsTab } from "@/features/users/useUserActions";
import { runSettingsSelection } from "./runSettingsSelection";

import { SettingsLoadError } from "./SettingsLoadError";
import { SettingsPage, SettingsSection } from "./SettingsSection";
import { useSettingsConnection } from "./useSettingsConnection";

const inviteSchema = z.object({ role: z.enum(["member", "admin"]), maxUses: z.number().int().min(1).max(100), expiresInDays: z.number().int().min(1).max(365) });
type InviteValues = z.infer<typeof inviteSchema>;

const userColumn = createDataTableColumns<UserFieldsFragment>();
const inviteColumn = createDataTableColumns<InviteTokenFieldsFragment>();
const inviteColumns = inviteColumn.columns([
  inviteColumn.accessor("id", { header: "Invite", width: 22, priority: 1, cardRole: "title", cell: ({ row }) => <TextCell identifier>{row.original.id}</TextCell> }),
  inviteColumn.accessor("role", { header: "Role", width: 8, priority: 2, cell: ({ row }) => <Badge size="sm" tone={row.original.role === "admin" ? "accent" : "neutral"}>{row.original.role === "admin" ? "Admin" : "Member"}</Badge> }),
  inviteColumn.accessor((token) => token.useCount, {
    id: "uses", header: "Uses", width: 10, priority: 2,
    cell: ({ row }) => (row.original.maxUses ? <MeterCell label="Uses" value={row.original.useCount / row.original.maxUses} max={1} tone="data" warningAt={2} dangerAt={2} valueText={`${row.original.useCount} of ${row.original.maxUses}`} /> : <TextCell muted>{`${row.original.useCount} · unlimited`}</TextCell>),
  }),
  inviteColumn.accessor((token) => token.expiresAt ?? "", { id: "expires", header: "Expires", width: 9, priority: 2, sortable: true, cell: ({ row }) => <RelativeTime value={parseTimestamp(row.original.expiresAt)} fallback="Never" /> }),
]);

export function UsersSettings() {
  const { user: me } = useSession();
  const users = useSettingsConnection(EntityUserListDocument, { orderBy: [{ username: "ASC" }] }, (data) => data.users);
  const invites = useSettingsConnection(EntityInviteTokenListDocument, { where: { isActive: { eq: true } }, orderBy: [{ createdAt: "DESC" }] }, (data) => data.inviteTokens);
  const userRows = users.rows;
  const inviteRows = invites.rows;

  const [createInvite, { loading: creatingInvite }] = useMutation(CreateInviteLinkDocument);
  const [deleteInvite] = useMutation(EntityInviteTokenDeleteDocument);
  const [inviting, setInviting] = useState(false);
  const [createdInvite, setCreatedInvite] = useState<{ url: string; expiresAt: string | null } | null>(null);
  const inviteForm = useForm<InviteValues>({ resolver: zodResolver(inviteSchema), defaultValues: { role: "member", maxUses: 1, expiresInDays: 7 } });

  const handleInviteDialogChange = (open: boolean) => {
    setInviting(open);
    if (!open) {
      setCreatedInvite(null);
      inviteForm.reset();
    }
  };

  const submitInvite = inviteForm.handleSubmit(async (values) => {
    if (!me) return;
    try {
      const { data } = await createInvite({ variables: { input: { role: values.role, maxUses: values.maxUses, expiresInDays: values.expiresInDays } } });
      const result = assertSuccess(data?.createInviteLink, "Could not create invite");
      if (!result.path) throw new Error("Could not create invite");
      const url = `${window.location.origin}${result.path}`;
      setCreatedInvite({ url, expiresAt: result.expiresAt ?? null });
      void copyText(url).then(() => toast.success("Invite link copied"), () => undefined);
      void invites.refetch();
    } catch (error) {
      toast.danger(errorMessage(error));
    }
  });

  const userColumns = useMemo(() => userColumn.columns([
    userColumn.accessor((user) => user.displayName ?? user.username, {
      id: "name", header: "User", width: 26, priority: 1, cardRole: "title", sortable: true,
      cell: ({ row }) => <UserIdentity user={row.original} self={row.original.id === me?.id} />,
    }),
    userColumn.accessor("role", { header: "Role", width: 8, priority: 2, sortable: true, cell: ({ row }) => <Badge size="sm" tone={row.original.role === "admin" ? "accent" : "neutral"}>{row.original.role === "admin" ? "Admin" : "Member"}</Badge> }),
    userColumn.accessor((user) => (user.isActive ? "active" : "disabled"), { id: "active", header: "Status", width: 8, priority: 2, cardRole: "status", cell: ({ row }) => <Badge size="sm" marker="dot" tone={row.original.isActive ? (row.original.mustChangePassword ? "warning" : "success") : "danger"}>{row.original.isActive ? (row.original.mustChangePassword ? "Temporary password" : "Active") : "Disabled"}</Badge> }),
    userColumn.accessor((user) => (user.twoFactorEnabledAt ? "on" : "off"), { id: "twoFactor", header: "Two-factor", width: 8, priority: 3, cell: ({ row }) => (row.original.twoFactorEnabledAt ? <Badge size="sm" marker="dot" tone="success">On</Badge> : <TextCell muted>Off</TextCell>) }),
    userColumn.accessor((user) => user.lastLoginAt ?? "", { id: "last", header: "Last sign-in", width: 9, priority: 3, sortable: true, sortDescFirst: true, cell: ({ row }) => <RelativeTime value={parseTimestamp(row.original.lastLoginAt)} fallback="Never" /> }),
    userColumn.accessor("createdAt", { header: "Joined", width: 9, priority: 4, sortable: true, sortDescFirst: true, cell: ({ row }) => <RelativeTime value={parseTimestamp(row.original.createdAt)} /> }),
  ]), [me?.id]);

  const refreshUsers = users.refetch;
  const [editing, setEditing] = useState<{ id: string; tab: UserSettingsTab } | null>(null);
  const openUser = useCallback((user: UserFieldsFragment, tab?: UserSettingsTab) => setEditing({ id: user.id, tab: tab ?? "profile" }), []);
  const refreshAfterChange = useCallback(() => void refreshUsers(), [refreshUsers]);
  const { actions: userActions, dialogs: userDialogs } = useUserActions<UserFieldsFragment>({ settings: openUser, onChanged: refreshAfterChange });

  const refreshInvites = invites.refetch;
  const inviteActions = useMemo(() => defineActions<InviteTokenFieldsFragment>("invite", [
    {
      id: "revoke", label: (rows) => rows.length === 1 ? "Revoke" : `Revoke ${rows.length} invites`, icon: IconTrash, group: "danger", bulk: true,
      confirm: (rows) => ({ title: rows.length === 1 ? "Revoke this invite?" : `Revoke ${rows.length} invites?`, body: "The links stop working immediately. Accounts already created with them are kept.", confirmLabel: "Revoke", tone: "danger" }),
      run: (rows) => runSettingsSelection(rows, "Revoke", (row) => row.id, async (row) => assertSuccess((await deleteInvite({ variables: { id: row.id } })).data?.deleteInviteToken, "Could not revoke invite"), refreshInvites),
      successMessage: (rows) => rows.length === 1 ? "Invite revoked" : `${rows.length} invites revoked`,
    },
  ]), [deleteInvite, refreshInvites]);

  return (
    <SettingsPage>
      <SettingsSection title="Users" actions={<Button size="sm" variant="primary" onPress={() => handleInviteDialogChange(true)}><IconPlus /> Invite</Button>}>
        <SettingsLoadError error={users.error} retry={users.refetch} hasRows={userRows.length > 0} />
        <LoadedDataTable<UserFieldsFragment> complete={!users.loading && !users.error} height="auto" selectable queryKey={me?.id} id={`librarian.${me?.id ?? "session"}.settings.users`} label="Users" columns={userColumns} defaultHiddenColumns={["twoFactor"]} rows={userRows} getRowId={(user) => user.id} getRowLabel={(user) => user.displayName ?? user.username} loading={users.loading && userRows.length === 0} actions={userActions} renderBulkActions={(rows) => <TableBulkActions set={userActions} rows={rows} noun={{ one: "user", other: "users" }} />} onRowOpen={(user) => openUser(user)} rowOpen="click" noun={{ one: "user", other: "users" }} emptyMessage="No users" />
      </SettingsSection>
      <SettingsSection title="Open invites" description="Active invites that can still be used. Links are shown only once when created; revoke an invite if a link was lost.">
        <SettingsLoadError error={invites.error} retry={invites.refetch} hasRows={inviteRows.length > 0} />
        <LoadedDataTable<InviteTokenFieldsFragment> complete={!invites.loading && !invites.error} height="auto" selectable queryKey={me?.id} id={`librarian.${me?.id ?? "session"}.settings.invites`} label="Open invites" columns={inviteColumns} rows={inviteRows} getRowId={(token) => token.id} getRowLabel={(token) => `Invite ${token.id}`} loading={invites.loading && inviteRows.length === 0} actions={inviteActions} renderBulkActions={(rows) => <TableBulkActions set={inviteActions} rows={rows} noun={{ one: "invite", other: "invites" }} />} noun={{ one: "invite", other: "invites" }} emptyMessage="No open invites" />
      </SettingsSection>

      {userDialogs}
      {editing ? (
        <UserSettingsDialog
          userId={editing.id}
          open
          onOpenChange={(next) => !next && setEditing(null)}
          tab={editing.tab}
          onTabChange={(tab) => setEditing((state) => (state ? { ...state, tab } : state))}
          onChanged={refreshAfterChange}
        />
      ) : null}
      <Dialog
        isOpen={inviting}
        onOpenChange={handleInviteDialogChange}
        title="Invite someone"
        size="sm"
        footer={createdInvite ? (
          <Button variant="primary" onPress={() => handleInviteDialogChange(false)}>Done</Button>
        ) : (
          <>
            <Button variant="ghost" onPress={() => handleInviteDialogChange(false)}>Cancel</Button>
            <Button variant="primary" onPress={() => void submitInvite()} isPending={creatingInvite}>Create link</Button>
          </>
        )}
      >
        {createdInvite ? (
          <div className="flex min-w-0 flex-col gap-3">
            <p className="text-body-sm text-muted">
              Share this link yourself — it is only shown once{createdInvite.expiresAt ? ` and expires ${formatDateTime(createdInvite.expiresAt)}` : ""}.
            </p>
            <Surface material="inset" padding="tile" radius="tile" className="flex min-w-0 items-center gap-2">
              <code className="min-w-0 flex-1 font-mono text-body-sm [overflow-wrap:anywhere]">{createdInvite.url}</code>
              <CopyButton value={createdInvite.url} label="Copy link" />
            </Surface>
          </div>
        ) : (
          <form onSubmit={submitInvite} noValidate>
            <FieldGroup>
              <FormSelectField control={inviteForm.control} name="role" label="Role" options={[{ key: "member", label: "Member", description: "Browse and play" }, { key: "admin", label: "Admin", description: "Manage libraries, sources and users" }]} />
              <FormNumberField control={inviteForm.control} name="maxUses" label="Maximum uses" min={1} max={100} suffix="uses" />
              <FormNumberField control={inviteForm.control} name="expiresInDays" label="Expires in" min={1} max={365} suffix="days" />
            </FieldGroup>
          </form>
        )}
      </Dialog>
    </SettingsPage>
  );
}
