import { renderHook } from "@testing-library/react";
import { describe, expect, it, vi } from "vitest";

import { fileFormat, isFileLinked, useFileActions, type FileEntity } from "../useFileActions";

vi.mock("@/lib/auth/useSession", () => ({ useIsAdmin: () => true }));
vi.mock("@/features/libraries/ManualMatchDialog", () => ({ ManualMatchDialog: () => null }));
vi.mock("@apollo/client/react", () => ({ useMutation: () => [vi.fn()] }));
const verification = vi.hoisted(() => ({ requests: [] as unknown[] }));
vi.mock("@/features/auth/protectedAction", () => ({
  requestVerification: (request: unknown) => { verification.requests.push(request); return Promise.reject(new Error("Cancelled. Nothing was changed.")); },
}));

const file = { id: "f1", path: "/media/Film (2020).mkv", movieId: null, episodeId: null, trackId: null, chapterId: null } as unknown as FileEntity;
const ids = (actions: ReturnType<typeof useFileActions>["actions"]) => actions.actions.map((action) => action.id);

describe("file actions", () => {
  it("asks for recent two-factor proof that says plainly the file leaves the disk", async () => {
    const { result } = renderHook(() => useFileActions());
    const remove = result.current.actions.actions.find((action) => action.id === "delete")!;
    expect(typeof remove.label === "function" ? remove.label([file]) : remove.label).toBe("Delete file");
    // The verification dialog is the one confirmation (design.md Q158).
    expect(remove.confirm).toBeUndefined();
    await expect(Promise.resolve().then(() => remove.run!([file], {} as never))).rejects.toThrow("Cancelled");
    expect(verification.requests).toEqual([expect.objectContaining({
      action: "DELETE_MEDIA_FILE_FROM_DISK",
      targetIds: ["f1"],
      title: expect.stringContaining("Film (2020).mkv"),
      body: expect.stringContaining("Permanently deletes"),
    })]);
  });

  it("offers the details action everywhere but the dialog itself", () => {
    expect(ids(renderHook(() => useFileActions()).result.current.actions)).toContain("details");
    expect(ids(renderHook(() => useFileActions(undefined, { inDialog: true })).result.current.actions)).not.toContain("details");
  });

  it("describes a file by what it is and what it belongs to", () => {
    expect(isFileLinked(file)).toBe(false);
    expect(isFileLinked({ ...file, movieId: "m1" })).toBe(true);
    expect(fileFormat({ resolution: "1920x808", videoCodec: "hevc", audioCodec: "ac3", isHdr: true, hdrType: "HDR10" })).toBe("1920x808 · HEVC · AC3 · HDR10");
  });
});
