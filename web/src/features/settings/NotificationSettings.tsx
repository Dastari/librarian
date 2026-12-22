import { useMutation } from "@apollo/client/react";
import { Form, FormActions, useAppForm } from "glass-ux/form";
import { IconMail } from "glass-ux/icons";
import { toast } from "glass-ux/toast";
import { z } from "zod";

import { Button } from "@/components/ui";
import { EntityEmailSettingsCreateDocument, EntityEmailSettingsListDocument, EntityEmailSettingsUpdateDocument, SendTestEmailDocument, type EntityEmailSettingsListQuery } from "@/graphql/generated/graphql";
import { formatDateTime } from "@/lib/format";
import { assertSuccess, errorMessage } from "@/lib/graphql/errors";
import { useLiveQuery as useQuery } from "@/lib/graphql/live/hooks";

import { TextRow, settingsFormBehaviour } from "./SettingFields";
import { SettingsPage, SettingsSection } from "./SettingsSection";

type Row = NonNullable<EntityEmailSettingsListQuery["emailSettingsRows"]["edges"][number]["node"]>;

const schemaFor = (hasKey: boolean) => z.object({
  enabled: z.boolean(),
  sender: z.string().trim(),
  apiKey: z.string().trim(),
  notifyReady: z.boolean(),
  notifyAttention: z.boolean(),
}).superRefine((values, context) => {
  if (!values.enabled) return;
  if (!values.sender) context.addIssue({ code: "custom", path: ["sender"], message: "Enter the address email is sent from" });
  if (!hasKey && !values.apiKey) context.addIssue({ code: "custom", path: ["apiKey"], message: "Enter an API key" });
});

/**
 * Notification email through SMTP2GO (design.md Q182). The key is written here and never read
 * back: the server stores it encrypted and only says whether it has one.
 */
export function NotificationSettings() {
  const { data, refetch } = useQuery(EntityEmailSettingsListDocument, { variables: { page: { limit: 1, offset: 0 } } });
  // Mounted once what is stored has arrived, so the form starts from it.
  if (!data) return null;
  const row = data.emailSettingsRows.edges[0]?.node ?? null;
  return <SettingsPage><EmailForm key={row?.id ?? "new"} row={row} refetch={refetch} /></SettingsPage>;
}

function EmailForm({ row, refetch }: { row: Row | null; refetch: () => Promise<unknown> }) {
  const [create] = useMutation(EntityEmailSettingsCreateDocument);
  const [update] = useMutation(EntityEmailSettingsUpdateDocument);
  const [test, testing] = useMutation(SendTestEmailDocument);
  const hasKey = Boolean(row?.hasApiKey);
  const schema = schemaFor(hasKey);
  const form = useAppForm({
    ...settingsFormBehaviour,
    defaultValues: {
      enabled: row?.enabled ?? false,
      sender: row?.sender ?? "",
      apiKey: "",
      notifyReady: row?.notifyReady ?? true,
      notifyAttention: row?.notifyAttention ?? true,
    },
    validators: { onDynamic: schema },
    onSubmit: async ({ value, formApi }) => {
      const { apiKey, ...values } = schema.parse(value);
      if (row) {
        const { data: result } = await update({ variables: { id: row.id, input: { ...values, ...(apiKey ? { apiKey } : {}) } } });
        assertSuccess(result?.updateEmailSettings, "Could not save email settings");
      } else {
        const { data: result } = await create({ variables: { input: { ...values, apiKey, hasApiKey: false } } });
        assertSuccess(result?.createEmailSettings, "Could not save email settings");
      }
      await refetch();
      formApi.reset({ ...values, apiKey: "" });
      toast.success("Email settings saved");
    },
  });
  const runTest = async () => {
    const { apiKey, sender } = form.state.values;
    try {
      const { data: result } = await test({ variables: { apiKey: apiKey.trim() || null, sender: sender.trim() || null } });
      if (result?.sendTestEmail.sentTo) toast.success(`Test email sent to ${result.sendTestEmail.sentTo}`);
      else toast.warning(result?.sendTestEmail.error ?? "The test email was not sent");
    } catch (error) { toast.danger(errorMessage(error)); }
  };
  const removeKey = async () => {
    if (!row) return;
    try {
      const { data: result } = await update({ variables: { id: row.id, input: { enabled: false, apiKey: "" } } });
      assertSuccess(result?.updateEmailSettings, "Could not remove the key");
      form.setFieldValue("enabled", false);
      await refetch();
      toast.success("Key removed");
    } catch (error) { toast.danger(errorMessage(error)); }
  };

  return (
    <Form form={form} className="settings-measure flex min-w-0 flex-col gap-8" onError={(error) => toast.danger(errorMessage(error, "Could not save email settings"))}>
      <form.Subscribe selector={(state) => state.isSubmitting}>
        {(submitting) => <>
          <SettingsSection
            title="Email"
            width="readable"
            description="Sent through SMTP2GO to the address on each person's account, at most every 10 minutes. The key is stored encrypted and never shown again."
            actions={<Button size="sm" variant="ghost" onPress={() => void runTest()} isPending={testing.loading}><IconMail size="md" /> Send test</Button>}
          >
            <form.AppField name="enabled">{(field) => <field.SwitchRow label="Enable" disabled={submitting} />}</form.AppField>
            <form.AppField name="sender">{() => <TextRow label="Sender" autoComplete="off" placeholder="librarian@example.com" disabled={submitting} />}</form.AppField>
            <form.AppField name="apiKey">
              {() => <TextRow label="API key" type="password" autoComplete="off" mono placeholder={hasKey ? "Saved. Enter a new key to replace it." : "From SMTP2GO"} disabled={submitting} />}
            </form.AppField>
          </SettingsSection>
          <SettingsSection title="Send an email when" width="readable">
            <form.AppField name="notifyReady">{(field) => <field.SwitchRow label="A download is ready to play" disabled={submitting} />}</form.AppField>
            <form.AppField name="notifyAttention">{(field) => <field.SwitchRow label="Something needs attention" disabled={submitting} />}</form.AppField>
          </SettingsSection>
          {row?.lastError ? <p role="status" className="text-label-sm text-danger">Last email failed: {row.lastError}</p>
            : row?.lastSentAt ? <p role="status" className="text-label-sm text-muted">Last email sent {formatDateTime(row.lastSentAt)}</p> : null}
          <FormActions>
            {hasKey ? <Button size="sm" variant="ghost" onPress={() => void removeKey()}>Remove key</Button> : null}
            <form.SubmitButton disabled={submitting}>Save</form.SubmitButton>
          </FormActions>
        </>}
      </form.Subscribe>
    </Form>
  );
}
