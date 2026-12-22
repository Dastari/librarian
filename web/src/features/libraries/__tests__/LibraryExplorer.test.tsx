import { render, screen, waitFor } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { ActionProvider } from "glass-ux/actions";
import { TooltipProvider } from "glass-ux/tooltip";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { LibraryExplorer, libraryFolder } from "../LibraryExplorer";

const root = "smb://nas/media/TV Shows";
const refresh = vi.fn();
const entry = (path: string, name: string, isDir = false) => ({ name, path: path + "/" + name, isDir, readable: true, size: isDir ? 0 : 4096 });
vi.mock("@/lib/graphql/live/hooks", () => ({
  useLiveQuery: (_: unknown, { variables }: { variables: { input?: { path: string; showHidden: boolean } } }) => {
    if (!variables.input) return { data: { mediaFiles: { edges: [] } } };
    const { path, showHidden } = variables.input;
    const entries = path === root ? [entry(path, "Example", true), entry(path, "readme.txt")] : [entry(path, "Episode.mkv")];
    if (showHidden) entries.push(entry(path, ".hidden"));
    return { data: { browseDirectory: { currentPath: path.endsWith("/missing") ? root : path, entries } }, refetch: refresh };
  },
}));

beforeEach(() => {
  refresh.mockResolvedValue({});
  vi.spyOn(HTMLElement.prototype, "getBoundingClientRect").mockImplementation(function (this: HTMLElement) {
    return new DOMRect(0, 0, this.hasAttribute("data-measure") ? 100 : 1200, 700);
  });
  vi.spyOn(HTMLElement.prototype, "offsetWidth", "get").mockReturnValue(1200);
  vi.spyOn(HTMLElement.prototype, "offsetHeight", "get").mockReturnValue(700);
  vi.spyOn(HTMLElement.prototype, "clientWidth", "get").mockReturnValue(1200);
  vi.spyOn(HTMLElement.prototype, "clientHeight", "get").mockReturnValue(700);
  vi.stubGlobal("IntersectionObserver", class { observe() {} unobserve() {} disconnect() {} });
});
afterEach(() => { vi.restoreAllMocks(); vi.unstubAllGlobals(); });
function mount() {
  render(<TooltipProvider><ActionProvider><LibraryExplorer library={{ id: "tv", name: "TV Shows", path: root }} /></ActionProvider></TooltipProvider>);
}
const button = (name: string) => screen.getByRole("button", { name });

describe("library explorer", () => {
  it("keeps navigation under the library for local and share paths", () => {
    expect(libraryFolder(root, root + "/Example/")).toBe(root + "/Example");
    expect(libraryFolder(root, root + " 2")).toBeNull();
    expect(libraryFolder(root, root + "/../Movies")).toBeNull();
    expect(libraryFolder("/media", "/media/Movies")).toBe("/media/Movies");
    expect(libraryFolder("/", "/media")).toBe("/media");
  });

  it("navigates, filters, refreshes and inspects a file outside the catalogue", async () => {
    mount();
    expect(button("Up one folder")).toBeDisabled();
    await userEvent.click(await screen.findByText("Example"));
    expect(await screen.findByText("Episode.mkv")).toBeVisible();
    await userEvent.click(button("Back"));
    await userEvent.click(button("Forward"));
    expect(await screen.findByText("Episode.mkv")).toBeVisible();
    await userEvent.click(button("Up one folder"));
    await userEvent.click(button("Refresh folder"));
    expect(refresh).toHaveBeenCalledOnce();
    await userEvent.click(button("Show hidden files"));
    expect(await screen.findByText(".hidden")).toBeVisible();
    await userEvent.type(screen.getByLabelText("Search this folder"), "readme");
    await waitFor(() => expect(screen.queryByText(".hidden")).toBeNull());
    await userEvent.click(screen.getByText("readme.txt"));
    expect(await screen.findByText("Not indexed")).toBeVisible();
    expect(screen.getByText(root + "/readme.txt")).toBeVisible();
  });

  it("does not show an ancestor as the requested folder when storage falls back", async () => {
    mount();
    await userEvent.click(button("Edit folder path"));
    const address = screen.getByLabelText("Folder path");
    await userEvent.clear(address);
    await userEvent.type(address, root + "/missing");
    await userEvent.click(button("Go"));
    expect(await screen.findByText(/This folder is unavailable/)).toBeVisible();
    expect(screen.queryByText("Episode.mkv")).toBeNull();
  });
});
