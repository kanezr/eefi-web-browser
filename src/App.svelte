<script lang="ts">
  import { onMount } from "svelte";
  import { invoke } from "@tauri-apps/api/core";
  import { listen } from "@tauri-apps/api/event";
  import { getCurrentWindow } from "@tauri-apps/api/window";
  import { ask, save } from "@tauri-apps/plugin-dialog";
  import { createResizeScheduler, loadBrowserBootstrap } from "./browser-runtime.mjs";
  import Home from "./Home.svelte";

  type Tab = {
    id: string;
    title: string;
    url: string;
    groupId: string | null;
    sleeping: boolean;
  };
  type TabStateSnapshot = { tabs: Tab[]; activeTabId: string | null };
  type TabGroup = { id: string; name: string; color: string };

  type PageEvent = {
    tabId: string;
    url: string;
    title?: string;
  };
  type DownloadSavePrompt = {
    promptId: string;
    url: string;
    suggestedPath: string;
  };
  type FindResult = {
    tabId: string;
    query: string;
    requestId: number;
    matchCount: number;
    activeMatchIndex: number;
    error: string | null;
  };
  type LibraryView =
    | "bookmarks"
    | "history"
    | "downloads"
    | "privacy"
    | "settings"
    | "extensions"
    | "tab-groups";
  type LibraryComponentType = typeof import("./Library.svelte").default;
  type Bookmark = { id: number; title: string; url: string; onBar: boolean };
  type Suggestion = { title: string; url: string };
  type AdblockStatus = {
    enabled: boolean;
    siteAllowed: boolean;
    blockedCount: number;
    filterListError: string | null;
  };
  type OnekoSettings = {
    enabled: boolean;
    speed: "slow" | "normal" | "fast";
    size: 1 | 2;
    showBrowserPages: boolean;
    hideOnSite: boolean;
    siteHost?: string;
  };
  type PageStatus = {
    adblock: AdblockStatus;
    oneko: OnekoSettings;
    bookmarked: boolean;
  };
  type UpdaterSettings = {
    channel: "stable" | "beta";
    automaticUpdates: boolean;
    checkOnStartup: boolean;
  };
  type UpdateCheck = {
    currentVersion: string;
    latestVersion: string | null;
    updateAvailable: boolean;
  };
  type TunnelStatus = {
    mode: "off" | "connecting" | "wireguard" | "error" | string;
    connected: boolean;
    bytesSent: number;
    bytesReceived: number;
  };

  let tabs: Tab[] = $state([]);
  let tabGroups: TabGroup[] = $state([]);
  let homeTabIds = $state<string[]>([]);
  let activeTabId = $state("");
  let privateMode = $state(false);
  let bookmarksBar: Bookmark[] = $state([]);
  let managerView = $state<LibraryView | null>(null);
  let LibraryComponent = $state<LibraryComponentType | undefined>(undefined);
  let libraryLoadPromise: Promise<LibraryComponentType> | undefined;
  let browserMenuOpen = $state(false);
  let contextTabId = $state("");
  let contextMenuPosition = $state({ x: 0, y: 0 });
  let browserMenuElement: HTMLDivElement;
  let tabContextMenuElement = $state<HTMLDivElement | undefined>(undefined);
  let address = $state("");
  let addressInput: HTMLInputElement;
  let findInput = $state<HTMLInputElement>();
  let contentArea: HTMLDivElement;
  let dragTabId = "";
  let isLoading = $state(false);
  let loadingTabIds = $state<string[]>([]);
  let message = $state("");
  let isBookmarked = $state(false);
  let suggestions = $state<Suggestion[]>([]);
  let adblockEnabled = $state(true);
  let currentSiteAllowed = $state(false);
  let blockedCount = $state(0);
  let filterListError = $state<string | null>(null);
  let tunnelStatus = $state<TunnelStatus>({
    mode: "off",
    connected: false,
    bytesSent: 0,
    bytesReceived: 0,
  });
  let tunnelStatusRevision = 0;
  let onekoSettings = $state<OnekoSettings>({
    enabled: false,
    speed: "normal",
    size: 1,
    showBrowserPages: false,
    hideOnSite: false,
  });
  let findOpen = $state(false);
  let findQuery = $state("");
  let findMatchCount = $state(0);
  let findActiveMatchIndex = $state(-1);
  let findError = $state("");
  let findRequestId = 0;
  let tabSelectionRequest = 0;
  let tabReorderRequest = 0;
  let suggestionTimer: number | undefined;
  let suggestionRequest = 0;
  let findTimer: number | undefined;
  let onekoSettingsRequest = 0;
  let adblockStatusRequest = 0;
  let bookmarkStatusRequest = 0;

  const activeTab = $derived(tabs.find((tab) => tab.id === activeTabId));
  const isSecure = $derived(activeTab?.url.startsWith("https://") ?? false);
  const activeHost = $derived(hostForUrl(activeTab?.url ?? ""));
  const canUseReaderMode = $derived(
    !managerView &&
      !homeTabIds.includes(activeTabId) &&
      !activeTab?.sleeping &&
      /^https?:\/\//i.test(activeTab?.url ?? ""),
  );
  const resizeScheduler = createResizeScheduler({
    requestFrame: (callback) => window.requestAnimationFrame(callback),
    cancelFrame: (frame) => window.cancelAnimationFrame(frame),
    getBounds: () => {
      if (!contentArea) return null;
      const rect = contentArea.getBoundingClientRect();
      return { x: rect.x, y: rect.y, width: rect.width, height: rect.height };
    },
    getActiveTabId: () => activeTabId,
    resize: (bounds) => invoke("resize_active_view", bounds),
    onError: (error) => {
      // The view can briefly be absent while the last tab is closing.
      if (activeTabId) showError(error);
    },
  });

  function setTabLoading(tabId: string, loading: boolean) {
    if (loading) {
      if (!loadingTabIds.includes(tabId)) loadingTabIds = [...loadingTabIds, tabId];
    } else {
      loadingTabIds = loadingTabIds.filter((id) => id !== tabId);
    }
    if (tabId === activeTabId) isLoading = loading && !homeTabIds.includes(tabId);
  }

  function hostForUrl(url: string) {
    try {
      return new URL(url).hostname;
    } catch {
      return "";
    }
  }

  function originForUrl(url: string) {
    try {
      return new URL(url).origin;
    } catch {
      return "";
    }
  }

  function isCurrentPageUrl(url: string) {
    const activeUrl = activeTab?.url ?? "";
    return url === activeUrl || (url === "" && activeUrl === "about:blank");
  }

  async function refreshTabGroups() {
    try {
      const [groups, currentTabs] = await Promise.all([
        invoke<TabGroup[]>("tab_groups_list"),
        invoke<Tab[]>("list_tabs"),
      ]);
      tabGroups = groups;
      tabs = currentTabs;
    } catch (error) {
      showError(error);
    }
  }

  function groupColor(groupId: string | null) {
    return tabGroups.find((group) => group.id === groupId)?.color ?? "transparent";
  }

  async function refreshPageStatus(url = activeTab?.url ?? "") {
    if (!isCurrentPageUrl(url)) return;
    const adblockRequest = ++adblockStatusRequest;
    const onekoRequest = ++onekoSettingsRequest;
    const bookmarkRequest = ++bookmarkStatusRequest;
    const requestedTabId = activeTabId;
    const requestedActiveUrl = activeTab?.url ?? "";
    const isCurrentPage = () =>
      requestedTabId === activeTabId && requestedActiveUrl === (activeTab?.url ?? "");
    try {
      const status = await invoke<PageStatus>("page_status", { url });
      if (!isCurrentPage()) return;
      if (adblockRequest === adblockStatusRequest) {
        adblockEnabled = status.adblock.enabled;
        currentSiteAllowed = status.adblock.siteAllowed;
        blockedCount = status.adblock.blockedCount;
        filterListError = status.adblock.filterListError;
      }
      if (onekoRequest === onekoSettingsRequest) onekoSettings = status.oneko;
      if (bookmarkRequest === bookmarkStatusRequest) isBookmarked = status.bookmarked;
    } catch (error) {
      if (
        isCurrentPage() &&
        (adblockRequest === adblockStatusRequest ||
          onekoRequest === onekoSettingsRequest ||
          bookmarkRequest === bookmarkStatusRequest)
      ) {
        showError(error);
      }
    }
  }

  async function refreshAdblockStatus(url = activeTab?.url ?? "") {
    if (!isCurrentPageUrl(url)) return;
    const host = hostForUrl(url);
    const request = ++adblockStatusRequest;
    const requestedTabId = activeTabId;
    const requestedActiveUrl = activeTab?.url ?? "";
    const isCurrentRequest = () =>
      request === adblockStatusRequest &&
      requestedTabId === activeTabId &&
      requestedActiveUrl === (activeTab?.url ?? "");
    try {
      const status = await invoke<AdblockStatus>("adblock_status", { host });
      if (!isCurrentRequest()) return;
      adblockEnabled = status.enabled;
      currentSiteAllowed = status.siteAllowed;
      blockedCount = status.blockedCount;
      filterListError = status.filterListError;
    } catch (error) {
      if (isCurrentRequest()) showError(error);
    }
  }

  async function refreshTunnelStatus() {
    const revision = ++tunnelStatusRevision;
    try {
      const status = await invoke<TunnelStatus>("tunnel_status");
      if (revision === tunnelStatusRevision) tunnelStatus = status;
    } catch (error) {
      if (revision === tunnelStatusRevision) showError(error);
    }
  }

  async function toggleAdblock() {
    const request = ++adblockStatusRequest;
    try {
      await invoke("adblock_set_enabled", { enabled: !adblockEnabled });
      if (request === adblockStatusRequest) await refreshAdblockStatus();
    } catch (error) {
      if (request === adblockStatusRequest) showError(error);
    }
  }

  async function toggleOneko() {
    const request = ++onekoSettingsRequest;
    try {
      const settings = await invoke<OnekoSettings>("oneko_toggle");
      if (request === onekoSettingsRequest) {
        onekoSettings = {
          ...settings,
          hideOnSite: onekoSettings.hideOnSite,
        };
      }
    } catch (error) {
      showError(error);
    }
  }

  async function toggleOnekoForSite() {
    if (!activeHost) return;
    const request = ++onekoSettingsRequest;
    try {
      const settings = await invoke<OnekoSettings>("oneko_site_visibility_set", {
        host: activeHost,
        hide: !onekoSettings.hideOnSite,
      });
      if (request === onekoSettingsRequest) onekoSettings = settings;
    } catch (error) {
      showError(error);
    }
  }

  async function toggleSiteAdblock() {
    const url = activeTab?.url ?? "";
    const host = hostForUrl(url);
    if (!host) return;
    const request = ++adblockStatusRequest;
    try {
      await invoke("adblock_set_site_allowed", {
        host,
        allowed: !currentSiteAllowed,
      });
      if (request === adblockStatusRequest && isCurrentPageUrl(url)) {
        await refreshAdblockStatus(url);
      }
    } catch (error) {
      if (request === adblockStatusRequest) showError(error);
    }
  }

  async function refreshBookmarkBar() {
    try {
      bookmarksBar = await invoke<Bookmark[]>("bookmarks_list", {
        query: null,
        barOnly: true,
        folderId: null,
      });
    } catch (error) {
      showError(error);
    }
  }

  async function refreshBookmarkStatus(url = activeTab?.url ?? "") {
    if (!isCurrentPageUrl(url)) return;
    const request = ++bookmarkStatusRequest;
    const requestedTabId = activeTabId;
    const requestedActiveUrl = activeTab?.url ?? "";
    const isCurrentRequest = () =>
      request === bookmarkStatusRequest &&
      requestedTabId === activeTabId &&
      requestedActiveUrl === (activeTab?.url ?? "");
    if (!/^https?:\/\//i.test(url)) {
      if (request === bookmarkStatusRequest) isBookmarked = false;
      return;
    }
    try {
      const bookmarked = await invoke<boolean>("bookmark_is_saved", { url });
      if (isCurrentRequest()) {
        isBookmarked = bookmarked;
      }
    } catch (error) {
      if (isCurrentRequest()) showError(error);
    }
  }

  async function newTab() {
    try {
      if (findOpen) closeFind();
      managerView = null;
      const tab = await invoke<Tab>("create_tab");
      tabs = [...tabs, tab];
      activeTabId = tab.id;
      setTabLoading(tab.id, false);
      await invoke("set_page_content_visible", { visible: false });
      homeTabIds = [...homeTabIds.filter((id) => id !== tab.id), tab.id];
      address = "";
      await refreshPageStatus("");
      await resizeContent();
      focusAddress();
    } catch (error) {
      showError(error);
    }
  }

  async function closeTab(tabId: string) {
    try {
      if (findOpen && tabId === activeTabId) closeFind();
      const state = await invoke<TabStateSnapshot>("close_tab", { tabId });
      tabs = state.tabs;
      activeTabId = state.activeTabId ?? tabs[0]?.id ?? "";
      loadingTabIds = loadingTabIds.filter((id) => tabs.some((tab) => tab.id === id));
      homeTabIds = homeTabIds.filter((id) => id !== tabId);
      if (activeTab?.url === "about:blank" && activeTabId && !homeTabIds.includes(activeTabId)) {
        homeTabIds = [...homeTabIds, activeTabId];
      }
      const activeIsHome = homeTabIds.includes(activeTabId) || activeTab?.url === "about:blank";
      isLoading = !activeIsHome && loadingTabIds.includes(activeTabId);
      address = activeIsHome ? "" : activeTab?.url ?? "";
      await invoke("set_page_content_visible", {
        visible: !managerView && !activeIsHome,
      });
      await refreshPageStatus(address);
      await resizeContent();
    } catch (error) {
      showError(error);
    }
  }

  async function selectTab(tabId: string) {
    const request = ++tabSelectionRequest;
    try {
      if (findOpen && tabId !== activeTabId) closeFind();
      const target = tabs.find((tab) => tab.id === tabId);
      if (target?.url === "about:blank" && !homeTabIds.includes(tabId)) {
        homeTabIds = [...homeTabIds, tabId];
      }
      const showHome = homeTabIds.includes(tabId);
      if (managerView || showHome) {
        await invoke("set_page_content_visible", { visible: false });
        if (request !== tabSelectionRequest) return;
      }
      const state = await invoke<TabStateSnapshot>("activate_tab", { tabId });
      if (request !== tabSelectionRequest) return;
      tabs = state.tabs;
      activeTabId = state.activeTabId ?? tabId;
      address = showHome ? "" : tabs.find((tab) => tab.id === tabId)?.url ?? "";
      if (!managerView && !showHome) {
        await invoke("set_page_content_visible", { visible: true });
        if (request !== tabSelectionRequest) return;
      }
      isLoading = !showHome && loadingTabIds.includes(tabId);
      await refreshPageStatus(address);
      if (request !== tabSelectionRequest) return;
      await resizeContent();
    } catch (error) {
      if (request === tabSelectionRequest) showError(error);
    }
  }

  async function navigate() {
    const input = address.trim();
    const tabId = activeTabId;
    if (!input || !tabId) return;
    try {
      if (browserMenuOpen) await closeBrowserMenu();
      const wasManagerOpen = managerView !== null;
      managerView = null;
      if (wasManagerOpen || homeTabIds.includes(tabId)) {
        await invoke("set_page_content_visible", { visible: true });
      }
      homeTabIds = homeTabIds.filter((id) => id !== tabId);
      setTabLoading(tabId, true);
      message = "";
      const url = await invoke<string>("navigate", {
        tabId,
        input,
      });
      if (activeTabId === tabId) address = url;
    } catch (error) {
      setTabLoading(tabId, false);
      showError(error);
    }
  }

  function updateSuggestions() {
    if (suggestionTimer !== undefined) window.clearTimeout(suggestionTimer);
    const query = address.trim();
    const queryLength = Array.from(query).length;
    const request = ++suggestionRequest;
    if (queryLength < 2 || queryLength > 256) {
      suggestions = [];
      return;
    }
    suggestionTimer = window.setTimeout(async () => {
      try {
        const results = await invoke<Suggestion[]>("omnibox_suggestions", { query });
        if (request !== suggestionRequest) return;
        suggestions = results;
      } catch (error) {
        if (request === suggestionRequest) showError(error);
      }
    }, 140);
  }

  async function navigateFromLibrary(url: string) {
    await closeManager();
    address = url;
    await navigate();
  }

  async function toggleBookmark() {
    const url = activeTab?.url ?? "";
    if (!/^https?:\/\//i.test(url) || !activeTab) return;
    try {
      if (isBookmarked) {
        const matches = await invoke<Bookmark[]>("bookmarks_list", {
          query: url,
          barOnly: false,
          folderId: null,
        });
        const bookmark = matches.find((entry) => entry.url === url);
        if (bookmark) await invoke("bookmark_delete", { id: bookmark.id });
      } else {
        await invoke("bookmark_create", {
          title: activeTab.title || url,
          url,
          folderId: null,
          onBar: true,
        });
      }
      await refreshBookmarkBar();
      await refreshBookmarkStatus(url);
    } catch (error) {
      showError(error);
    }
  }

  async function openManager(view: LibraryView) {
    try {
      if (findOpen) closeFind();
      await loadLibraryComponent();
      await invoke("set_page_content_visible", { visible: false });
      browserMenuOpen = false;
      managerView = view;
    } catch (error) {
      showError(error);
    }
  }

  function loadLibraryComponent() {
    if (LibraryComponent) return Promise.resolve(LibraryComponent);
    if (!libraryLoadPromise) {
      libraryLoadPromise = import("./Library.svelte")
        .then(({ default: component }) => {
          LibraryComponent = component;
          return component;
        })
        .catch((error: unknown) => {
          libraryLoadPromise = undefined;
          throw error;
        });
    }
    return libraryLoadPromise;
  }

  function toggleBrowserMenu() {
    browserMenuOpen = !browserMenuOpen;
  }

  function closeBrowserMenu() {
    browserMenuOpen = false;
  }

  function closeMenuFromOutside(event: PointerEvent) {
    if (browserMenuOpen && !browserMenuElement?.contains(event.target as Node)) {
      void closeBrowserMenu();
    }
    if (contextTabId && !tabContextMenuElement?.contains(event.target as Node)) {
      contextTabId = "";
    }
  }

  async function newTabFromMenu() {
    await closeBrowserMenu();
    await newTab();
  }

  async function reopenClosedTab() {
    try {
      if (browserMenuOpen) await closeBrowserMenu();
      if (findOpen) closeFind();
      managerView = null;
      const tab = await invoke<Tab | null>("reopen_closed_tab");
      if (!tab) {
        showError("There are no recently closed tabs to reopen.");
        return;
      }
      tabs = [...tabs, tab];
      activeTabId = tab.id;
      const isHome = tab.url === "about:blank";
      homeTabIds = isHome
        ? [...homeTabIds.filter((id) => id !== tab.id), tab.id]
        : homeTabIds.filter((id) => id !== tab.id);
      address = isHome ? "" : tab.url;
      setTabLoading(tab.id, !isHome);
      await invoke("set_page_content_visible", { visible: !isHome });
      await refreshPageStatus(address);
      await resizeContent();
      if (isHome) focusAddress();
    } catch (error) {
      showError(error);
    }
  }

  async function openPrivateWindow() {
    try {
      await closeBrowserMenu();
      await invoke<string>("open_private_window");
    } catch (error) {
      showError(error);
    }
  }

  async function openBrowserWindow() {
    try {
      await closeBrowserMenu();
      await invoke<string>("open_browser_window");
    } catch (error) {
      showError(error);
    }
  }

  function showTabContextMenu(event: MouseEvent, tabId: string) {
    event.preventDefault();
    contextTabId = tabId;
    contextMenuPosition = { x: event.clientX, y: event.clientY };
  }

  async function detachTabToNewWindow() {
    const tabId = contextTabId;
    if (!tabId) return;
    contextTabId = "";
    try {
      const state = await invoke<TabStateSnapshot>("detach_tab_to_new_window", { tabId });
      tabs = state.tabs;
      activeTabId = state.activeTabId ?? tabs[0]?.id ?? "";
      loadingTabIds = loadingTabIds.filter((id) => tabs.some((tab) => tab.id === id));
      homeTabIds = homeTabIds.filter((id) => tabs.some((tab) => tab.id === id));
      if (activeTab?.url === "about:blank" && activeTabId && !homeTabIds.includes(activeTabId)) {
        homeTabIds = [...homeTabIds, activeTabId];
      }
      address = homeTabIds.includes(activeTabId) ? "" : activeTab?.url ?? "";
      isLoading = !homeTabIds.includes(activeTabId) && loadingTabIds.includes(activeTabId);
      await invoke("set_page_content_visible", {
        visible: !managerView && !homeTabIds.includes(activeTabId),
      });
      await refreshPageStatus(address);
      await resizeContent();
    } catch (error) {
      showError(error);
    }
  }

  async function closeManager() {
    if (!managerView) return;
    managerView = null;
    try {
      const activeIsHome =
        homeTabIds.includes(activeTabId) || activeTab?.url === "about:blank";
      if (activeTab?.url === "about:blank" && !homeTabIds.includes(activeTabId)) {
        homeTabIds = [...homeTabIds, activeTabId];
      }
      await invoke("set_page_content_visible", { visible: !activeIsHome });
      await resizeContent();
    } catch (error) {
      showError(error);
    }
  }

  async function showHomePage() {
    if (!activeTabId) return;
    try {
      if (findOpen) closeFind();
      if (browserMenuOpen) await closeBrowserMenu();
      managerView = null;
      await invoke("set_page_content_visible", { visible: false });
      homeTabIds = [...homeTabIds.filter((id) => id !== activeTabId), activeTabId];
      address = "";
      isLoading = false;
      await resizeContent();
    } catch (error) {
      showError(error);
    }
  }

  async function runAction(action: "go_back" | "go_forward" | "reload" | "hard_reload" | "stop" | "go_home") {
    const tabId = activeTabId;
    if (!tabId) return;
    if (action === "go_home") {
      await showHomePage();
      return;
    }
    try {
      if (browserMenuOpen) await closeBrowserMenu();
      if (homeTabIds.includes(tabId)) {
        if (activeTab?.url === "about:blank") return;
        homeTabIds = homeTabIds.filter((id) => id !== tabId);
        address = activeTab?.url ?? "";
        await invoke("set_page_content_visible", { visible: true });
      }
      await invoke(action, { tabId });
      if (action === "reload" || action === "hard_reload") setTabLoading(tabId, true);
      if (action === "stop") setTabLoading(tabId, false);
    } catch (error) {
      showError(error);
    }
  }

  async function toggleReaderMode() {
    if (!canUseReaderMode) return;
    try {
      await invoke("toggle_reader_mode");
    } catch (error) {
      showError(error);
    }
  }

  function openFind() {
    if (managerView) return;
    findOpen = true;
    findError = "";
    requestAnimationFrame(() => {
      findInput?.focus();
      findInput?.select();
      scheduleResizeContent();
      if (findQuery) void findInPage(0);
    });
  }

  function closeFind() {
    if (!findOpen) return;
    findOpen = false;
    findError = "";
    findMatchCount = 0;
    findActiveMatchIndex = -1;
    if (findTimer !== undefined) window.clearTimeout(findTimer);
    const tabId = activeTabId;
    if (tabId) {
      const requestId = ++findRequestId;
      void invoke("find_in_page", {
        tabId,
        query: "",
        requestId,
        direction: 0,
        startNewSearch: false,
        restorePageFocus: true,
      }).catch(showError);
    }
    scheduleResizeContent();
  }

  function scheduleFind() {
    if (findTimer !== undefined) window.clearTimeout(findTimer);
    findError = "";
    findTimer = window.setTimeout(() => {
      findTimer = undefined;
      void findInPage(0);
    }, 100);
  }

  async function findInPage(direction: -1 | 0 | 1) {
    if (!activeTabId) return;
    const pendingInput = findTimer !== undefined;
    if (pendingInput) {
      window.clearTimeout(findTimer);
      findTimer = undefined;
    }
    const startNewSearch = direction === 0 || pendingInput;
    const requestId = ++findRequestId;
    try {
      await invoke("find_in_page", {
        tabId: activeTabId,
        query: findQuery,
        requestId,
        direction,
        startNewSearch,
        restorePageFocus: false,
      });
    } catch (error) {
      findError = error instanceof Error ? error.message : String(error);
    }
  }

  async function toggleDevtools() {
    try {
      if (browserMenuOpen) await closeBrowserMenu();
      await invoke("toggle_devtools");
    } catch (error) {
      showError(error);
    }
  }

  function pdfFilename(title: string) {
    let filename = title
      .replace(/\.pdf$/i, "")
      .replace(/[<>:"/\\|?*\u0000-\u001f]/g, "_")
      .replace(/[. ]+$/g, "")
      .trim()
      .slice(0, 120);
    if (!filename || /^(con|prn|aux|nul|com[1-9]|lpt[1-9])$/i.test(filename)) {
      filename = filename ? `_${filename}` : "webpage";
    }
    return `${filename}.pdf`;
  }

  async function printPage() {
    try {
      if (browserMenuOpen) await closeBrowserMenu();
      await invoke("print_page");
    } catch (error) {
      showError(error);
    }
  }

  async function savePageAsPdf() {
    if (!activeTab || !activeTabId) return;
    if (activeTab.sleeping) {
      showError("Wake the sleeping tab before saving it as a PDF.");
      return;
    }
    const tabId = activeTabId;
    try {
      if (browserMenuOpen) await closeBrowserMenu();
      const filePath = await save({
        title: "Save page as PDF",
        defaultPath: pdfFilename(activeTab.title || "webpage"),
        filters: [{ name: "PDF document", extensions: ["pdf"] }],
      });
      if (!filePath) return;
      const savedPath = await invoke<string>("save_page_as_pdf", { tabId, filePath });
      showTemporaryMessage(`PDF saved: ${savedPath}`);
    } catch (error) {
      showError(error);
    }
  }

  function resizeContent() {
    return resizeScheduler.flush();
  }

  function scheduleResizeContent() {
    resizeScheduler.schedule();
  }

  function focusAddress() {
    requestAnimationFrame(() => {
      addressInput?.focus();
      addressInput?.select();
    });
  }

  function showError(error: unknown) {
    showTemporaryMessage(error instanceof Error ? error.message : String(error));
  }

  function showTemporaryMessage(value: string) {
    message = value;
    window.setTimeout(() => {
      if (message === value) message = "";
    }, 5000);
  }

  async function checkForUpdatesAtStartup() {
    if (privateMode || getCurrentWindow().label !== "main") return;
    try {
      const settings = await invoke<UpdaterSettings>("updater_settings_get");
      if (!settings.checkOnStartup) return;
      const result = await invoke<UpdateCheck>("updater_check");
      if (!result.updateAvailable || !result.latestVersion) return;

      if (settings.automaticUpdates) {
        message = `Installing Eefi Browser v${result.latestVersion}…`;
        await invoke("updater_install", { version: result.latestVersion });
        return;
      }

      const accepted = await ask(
        `Eefi Browser v${result.latestVersion} is available. Download and install it now?`,
        { title: "Eefi Browser update", kind: "info" },
      );
      if (accepted) {
        await invoke("updater_install", { version: result.latestVersion });
      }
    } catch (error) {
      showError(error);
    }
  }

  function onTabKeydown(event: KeyboardEvent, tabId: string) {
    if (event.key === "Enter" || event.key === " ") {
      event.preventDefault();
      void selectTab(tabId);
    }
  }

  function dropTab(targetId: string) {
    if (!dragTabId || dragTabId === targetId) return;
    const from = tabs.findIndex((tab) => tab.id === dragTabId);
    const to = tabs.findIndex((tab) => tab.id === targetId);
    if (from < 0 || to < 0) return;
    const reordered = [...tabs];
    const [moved] = reordered.splice(from, 1);
    reordered.splice(to, 0, moved);
    tabs = reordered;
    dragTabId = "";
    const request = ++tabReorderRequest;
    void invoke<TabStateSnapshot>("reorder_tabs", {
      order: tabs.map((tab) => tab.id),
    })
      .then((state) => {
        const currentIds = new Set(tabs.map((tab) => tab.id));
        if (
          request === tabReorderRequest &&
          state.tabs.length === tabs.length &&
          state.tabs.every((tab) => currentIds.has(tab.id))
        ) {
          tabs = state.tabs;
        }
      })
      .catch((error) => {
        if (request === tabReorderRequest) showError(error);
      });
  }

  onMount(() => {
    let unlistenNavigation: (() => void) | undefined;
    let unlistenTitle: (() => void) | undefined;
    let unlistenTabSleep: (() => void) | undefined;
    let unlistenFindOpen: (() => void) | undefined;
    let unlistenFindResult: (() => void) | undefined;
    let unlistenReopenClosedTab: (() => void) | undefined;
    let unlistenUrlChanged: (() => void) | undefined;
    let unlistenDownloadSavePrompt: (() => void) | undefined;
    let unlistenOneko: (() => void) | undefined;
    let unlistenTunnelStatus: (() => void) | undefined;
    let observer: ResizeObserver | undefined;
    let tunnelStatusTimer: number | undefined;
    let disposed = false;

    void (async () => {
      try {
        unlistenNavigation = await listen<PageEvent>("browser:navigation", ({ payload }) => {
          tabs = tabs.map((tab) =>
            tab.id === payload.tabId ? { ...tab, url: payload.url } : tab,
          );
          setTabLoading(payload.tabId, payload.title !== "finished");
          if (payload.tabId === activeTabId) {
            address = payload.url === "about:blank" ? "" : payload.url;
            if (payload.title === "finished") {
              void refreshPageStatus(payload.url);
            }
          }
        });
        unlistenTitle = await listen<PageEvent>("browser:title", ({ payload }) => {
          tabs = tabs.map((tab) =>
            tab.id === payload.tabId ? { ...tab, title: payload.title ?? tab.title } : tab,
          );
        });
        unlistenTabSleep = await listen<{ tabId: string; sleeping: boolean }>(
          "browser:tab-sleep",
          ({ payload }) => {
            tabs = tabs.map((tab) =>
              tab.id === payload.tabId ? { ...tab, sleeping: payload.sleeping } : tab,
            );
            if (!payload.sleeping && payload.tabId === activeTabId) {
              resizeScheduler.invalidate();
              scheduleResizeContent();
            }
          },
        );
        unlistenFindOpen = await listen("browser:find-open", () => openFind());
        unlistenReopenClosedTab = await listen(
          "browser:reopen-closed-tab",
          () => void reopenClosedTab(),
        );
        unlistenUrlChanged = await listen<PageEvent>(
          "browser:url-changed",
          ({ payload }) => {
            const previousUrl = tabs.find((tab) => tab.id === payload.tabId)?.url;
            tabs = tabs.map((tab) =>
              tab.id === payload.tabId ? { ...tab, url: payload.url } : tab,
            );
            if (payload.tabId === activeTabId && previousUrl !== payload.url) {
              address = payload.url;
              void refreshPageStatus(payload.url);
            }
          },
        );
        unlistenDownloadSavePrompt = await listen<DownloadSavePrompt>(
          "browser:download-save-prompt",
          async ({ payload }) => {
            let path: string | null = null;
            try {
              path = await save({
                title: "Save downloaded file",
                defaultPath: payload.suggestedPath,
              });
            } catch (error) {
              showError(error);
            }
            try {
              await invoke("resolve_download_save_path", {
                promptId: payload.promptId,
                path,
              });
            } catch (error) {
              showError(error);
            }
          },
        );
        unlistenFindResult = await listen<FindResult>(
          "browser:find-result",
          ({ payload }) => {
            if (
              payload.tabId !== activeTabId ||
              payload.query !== findQuery ||
              payload.requestId !== findRequestId ||
              !findOpen
            ) {
              return;
            }
            findMatchCount = payload.matchCount;
            findActiveMatchIndex = payload.activeMatchIndex;
            findError = payload.error ?? "";
          },
        );
        unlistenOneko = await listen<OnekoSettings>("oneko-toggled", ({ payload }) => {
          onekoSettingsRequest += 1;
          if (payload.siteHost) {
            if (payload.siteHost === activeHost) {
              onekoSettings = { ...onekoSettings, hideOnSite: payload.hideOnSite };
            }
            return;
          }
          onekoSettings = { ...payload, hideOnSite: onekoSettings.hideOnSite };
        });
        unlistenTunnelStatus = await listen<TunnelStatus>(
          "tunnel-state-changed",
          ({ payload }) => {
            tunnelStatusRevision += 1;
            tunnelStatus = payload;
          },
        );
        tunnelStatusTimer = window.setInterval(() => {
          if (tunnelStatus.mode === "off" || tunnelStatus.mode === "error") return;
          void refreshTunnelStatus();
        }, 1500);
        if (disposed) {
          unlistenNavigation();
          unlistenTitle();
          unlistenTabSleep();
          unlistenFindOpen();
          unlistenFindResult();
          unlistenReopenClosedTab();
          unlistenUrlChanged();
          unlistenDownloadSavePrompt();
          unlistenOneko();
          unlistenTunnelStatus();
          return;
        }
        const bootstrap = await loadBrowserBootstrap(invoke);
        privateMode = bootstrap.privateMode;
        tabs = bootstrap.tabs;
        tabGroups = bootstrap.groups;
        activeTabId = bootstrap.activeTabId ?? tabs[0]?.id ?? "";
        if (activeTab?.url === "about:blank") {
          homeTabIds = [activeTab.id];
          await invoke("set_page_content_visible", { visible: false });
        }
        address = homeTabIds.includes(activeTabId) ? "" : activeTab?.url ?? "";
        await Promise.all([
          refreshPageStatus(address),
          refreshBookmarkBar(),
          refreshBookmarkStatus(),
          refreshTunnelStatus(),
        ]);
        await resizeContent();
        focusAddress();
        window.setTimeout(() => void checkForUpdatesAtStartup(), 1500);
        observer = new ResizeObserver(scheduleResizeContent);
        if (contentArea) observer.observe(contentArea);
      } catch (error) {
        showError(error);
      }
    })();

    const onKeydown = (event: KeyboardEvent) => {
      const modifier = event.ctrlKey || event.metaKey;
      if (modifier && event.key.toLowerCase() === "p") {
        event.preventDefault();
        void printPage();
      } else if (modifier && event.key.toLowerCase() === "f") {
        event.preventDefault();
        openFind();
      } else if (modifier && event.key.toLowerCase() === "l") {
        event.preventDefault();
        focusAddress();
      } else if (modifier && event.shiftKey && !event.altKey && event.key.toLowerCase() === "t") {
        event.preventDefault();
        void reopenClosedTab();
      } else if (modifier && event.key.toLowerCase() === "t") {
        event.preventDefault();
        void newTab();
      } else if (modifier && event.key.toLowerCase() === "w") {
        event.preventDefault();
        if (activeTabId) void closeTab(activeTabId);
      } else if (modifier && event.key.toLowerCase() === "r") {
        event.preventDefault();
        void runAction("reload");
      } else if (modifier && event.key.toLowerCase() === "d") {
        event.preventDefault();
        void toggleBookmark();
      } else if (modifier && event.key.toLowerCase() === "h") {
        event.preventDefault();
        void openManager("history");
      } else if (modifier && event.shiftKey && !event.altKey && event.key.toLowerCase() === "k") {
        event.preventDefault();
        void toggleOneko();
      } else if (
        modifier &&
        event.shiftKey &&
        !event.altKey &&
        event.key.toLowerCase() === "v" &&
        !(event.target instanceof HTMLElement &&
          (event.target.isContentEditable || event.target.matches("input, textarea, select")))
      ) {
        event.preventDefault();
        void openManager("settings");
      } else if (modifier && event.key.toLowerCase() === "j") {
        event.preventDefault();
        void openManager("downloads");
      } else if (event.altKey && event.key === "ArrowLeft") {
        event.preventDefault();
        void runAction("go_back");
      } else if (event.altKey && event.key === "ArrowRight") {
        event.preventDefault();
        void runAction("go_forward");
      } else if (event.key === "F5") {
        event.preventDefault();
        void runAction(event.ctrlKey ? "hard_reload" : "reload");
      } else if (event.key === "F12") {
        event.preventDefault();
        void toggleDevtools();
      } else if (event.key === "Escape" && contextTabId) {
        event.preventDefault();
        contextTabId = "";
      } else if (event.key === "Escape" && findOpen) {
        event.preventDefault();
        closeFind();
      } else if (event.key === "Escape" && browserMenuOpen) {
        event.preventDefault();
        void closeBrowserMenu();
      } else if (event.key === "Escape" && isLoading) {
        void runAction("stop");
      }
    };
    window.addEventListener("keydown", onKeydown);

    return () => {
      disposed = true;
      if (suggestionTimer !== undefined) window.clearTimeout(suggestionTimer);
      suggestionTimer = undefined;
      suggestionRequest++;
      unlistenNavigation?.();
      unlistenTitle?.();
      unlistenTabSleep?.();
      unlistenFindOpen?.();
      unlistenFindResult?.();
      unlistenReopenClosedTab?.();
      unlistenUrlChanged?.();
      unlistenDownloadSavePrompt?.();
      unlistenOneko?.();
      unlistenTunnelStatus?.();
      if (tunnelStatusTimer !== undefined) window.clearInterval(tunnelStatusTimer);
      observer?.disconnect();
      window.removeEventListener("keydown", onKeydown);
      if (findTimer !== undefined) window.clearTimeout(findTimer);
      resizeScheduler.cancel();
    };
  });
</script>

<svelte:head>
  <title>
    {privateMode ? "Private - " : ""}
    {homeTabIds.includes(activeTabId)
      ? "Home - Eefi Browser"
      : activeTab?.title
        ? `${activeTab.title} - Eefi Browser`
        : "Eefi Browser"}
  </title>
</svelte:head>

<svelte:window onpointerdown={closeMenuFromOutside} />

<main class:find-open={findOpen} class:menu-open={browserMenuOpen} class="browser">
  <div class="tab-row" role="tablist" aria-label="Browser tabs">
    {#each tabs as tab (tab.id)}
      {@const group = tabGroups.find((entry) => entry.id === tab.groupId)}
      <div
        class:active={tab.id === activeTabId}
        class:grouped={group !== undefined}
        class="tab"
        style={`--tab-group-color: ${groupColor(tab.groupId)}`}
        role="tab"
        aria-selected={tab.id === activeTabId}
        tabindex="0"
        draggable="true"
        onclick={() => void selectTab(tab.id)}
        onkeydown={(event) => onTabKeydown(event, tab.id)}
        ondragstart={() => (dragTabId = tab.id)}
        ondragend={() => (dragTabId = "")}
        ondragover={(event) => event.preventDefault()}
        ondrop={() => dropTab(tab.id)}
        onauxclick={(event) => {
          if (event.button === 1) void closeTab(tab.id);
        }}
        oncontextmenu={(event) => showTabContextMenu(event, tab.id)}
        title={`${group ? `${group.name} · ` : ""}${tab.url || "New tab"}`}
      >
        {#if group}<span class="tab-group-mark" aria-hidden="true"></span>{/if}
        {#if tab.sleeping}<span class="tab-sleep-indicator" aria-label="Sleeping tab" title="Sleeping tab">Zz</span>{/if}
        <span class="tab-favicon">{tab.url.startsWith("https://") ? "●" : "○"}</span>
        <span class="tab-title">{tab.title || (tab.url === "about:blank" ? "New tab" : tab.url)}</span>
        <button
          class="tab-close"
          aria-label="Close tab"
          onclick={(event) => {
            event.stopPropagation();
            void closeTab(tab.id);
          }}
        >×</button>
      </div>
    {/each}
    {#if contextTabId}
      <div
        class="tab-context-menu"
        bind:this={tabContextMenuElement}
        role="menu"
        style={`left: ${contextMenuPosition.x}px; top: ${contextMenuPosition.y}px`}
      >
        <button role="menuitem" onclick={() => void detachTabToNewWindow()}>
          Move tab to new window
        </button>
      </div>
    {/if}
    <button class="new-tab" aria-label="New tab" title="New tab (Ctrl+T)" onclick={() => void newTab()}>
      +
    </button>
    <div class="window-fill"></div>
    {#if privateMode}<span class="private-mark">Private</span>{/if}
    <span class="brand-mark" aria-label="Eefi Browser">eefi</span>
  </div>

  <nav class="toolbar" aria-label="Navigation toolbar">
    <div class="navigation-controls">
      <button class="icon-button" aria-label="Back" title="Back (Alt+Left)" onclick={() => void runAction("go_back")}>←</button>
      <button class="icon-button" aria-label="Forward" title="Forward (Alt+Right)" onclick={() => void runAction("go_forward")}>→</button>
      <button
        class="icon-button"
        aria-label={isLoading ? "Stop loading" : "Reload"}
        title={isLoading ? "Stop" : "Reload (Ctrl+R)"}
        onclick={() => void runAction(isLoading ? "stop" : "reload")}
      >{isLoading ? "×" : "↻"}</button>
      <button class="icon-button home-button" aria-label="Home" title="Home" onclick={() => void runAction("go_home")}>⌂</button>
      <button
        class="icon-button"
        aria-label="Toggle Reader Mode"
        title="Reader Mode"
        disabled={!canUseReaderMode}
        onclick={() => void toggleReaderMode()}
      >¶</button>
    </div>

    <form class="omnibox" onsubmit={(event) => { event.preventDefault(); void navigate(); }}>
      <span class:secure={isSecure} class="security-indicator" aria-label={isSecure ? "Secure connection" : "Connection not secure"}>
        {isSecure ? "▣" : "ⓘ"}
      </span>
      {#if tunnelStatus.mode !== "off"}
        <span
          class="tunnel-security-indicator"
          class:tunnel-error={tunnelStatus.mode === "error"}
          class:tunnel-connecting={tunnelStatus.mode === "connecting"}
          aria-label={`Browser tunnel ${tunnelStatus.mode}`}
          title={`Browser tunnel (this browser only): ${tunnelStatus.mode}`}
        >⇄</span>
      {/if}
      <input
        bind:this={addressInput}
        bind:value={address}
        list="omnibox-suggestions"
        oninput={updateSuggestions}
        aria-label="Search or enter address"
        autocomplete="off"
        autocapitalize="off"
        spellcheck="false"
        placeholder="Search or enter address"
      />
      <datalist id="omnibox-suggestions">
        {#each suggestions as suggestion (suggestion.url)}
          <option value={suggestion.url}>{suggestion.title}</option>
        {/each}
      </datalist>
      {#if address}
        <span class="omnibox-url-preview" aria-hidden="true">{address}</span>
      {/if}
      {#if isLoading}<span class="loading-indicator" aria-label="Loading"></span>{/if}
      <button class="go-button" type="submit" aria-label="Go">↵</button>
    </form>

    <button
      class:bookmarked={isBookmarked}
      class="icon-button library-action"
      aria-label={isBookmarked ? "Remove bookmark" : "Bookmark this page"}
      title={isBookmarked ? "Remove bookmark" : "Bookmark this page"}
      onclick={() => void toggleBookmark()}
    >{isBookmarked ? "★" : "☆"}</button>
    <button class="icon-button library-action" aria-label="Bookmarks" title="Bookmarks" onclick={() => void openManager("bookmarks")}>▤</button>
    <button class="icon-button library-action" aria-label="History" title="History" onclick={() => void openManager("history")}>◷</button>
    <button class="icon-button library-action" aria-label="Downloads" title="Downloads" onclick={() => void openManager("downloads")}>↓</button>
    <button class="icon-button library-action" aria-label="Privacy settings" title="Privacy settings" onclick={() => void openManager("privacy")}>⚙</button>
    <button
      class:tunnel-connected={tunnelStatus.connected}
      class:tunnel-error={tunnelStatus.mode === "error"}
      class:tunnel-connecting={tunnelStatus.mode === "connecting"}
      class="icon-button library-action tunnel-button"
      aria-label={`Browser tunnel (this browser only): ${tunnelStatus.mode}`}
      aria-pressed={tunnelStatus.mode !== "off"}
      title={`Browser tunnel (this browser only): ${tunnelStatus.mode} · Ctrl+Shift+V`}
      onclick={() => void openManager("settings")}
    >⇄</button>
    <button
      class:oneko-on={onekoSettings.enabled}
      class="icon-button library-action oneko-button"
      aria-label={onekoSettings.enabled ? "Turn Oneko cat off" : "Turn Oneko cat on"}
      aria-pressed={onekoSettings.enabled}
      title={`Oneko cat ${onekoSettings.enabled ? "on" : "off"} (Ctrl+Shift+K)`}
      onclick={() => void toggleOneko()}
    >🐈</button>
    <button
      class:site-hidden={onekoSettings.hideOnSite}
      class="icon-button library-action oneko-site-button"
      aria-label={onekoSettings.hideOnSite ? `Show Oneko cat on ${activeHost}` : `Hide Oneko cat on ${activeHost}`}
      title={`${onekoSettings.hideOnSite ? "Show" : "Hide"} Oneko cat on ${activeHost || "this site"}`}
      disabled={!activeHost}
      onclick={() => void toggleOnekoForSite()}
    >⊘</button>
    <button
      class:site-allowed={currentSiteAllowed}
      class:filter-list-error={filterListError !== null}
      class="icon-button adblock-button"
      aria-label={currentSiteAllowed ? `Enable ad blocking on ${activeHost}` : `Allow ads on ${activeHost}`}
      title={`${currentSiteAllowed ? "Enable" : "Disable"} ad blocking for ${activeHost || "this site"}${blockedCount ? ` · ${blockedCount} blocked` : ""}${filterListError ? ` · Filter list update issue: ${filterListError}` : ""}`}
      disabled={!activeHost}
      onclick={() => void toggleSiteAdblock()}
    >
      ⛨{#if blockedCount}<span class="blocked-count">{blockedCount > 99 ? "99+" : blockedCount}</span>{/if}
    </button>
    <button
      class:adblock-off={!adblockEnabled}
      class:filter-list-error={filterListError !== null}
      class="icon-button adblock-button"
      aria-label={adblockEnabled ? "Disable ad blocker" : "Enable ad blocker"}
      title={`${adblockEnabled ? "Disable ad blocker" : "Enable ad blocker"}${filterListError ? ` · Filter list update issue: ${filterListError}` : ""}`}
      onclick={() => void toggleAdblock()}
    >◈</button>
    <div class="browser-menu" bind:this={browserMenuElement}>
      <button
        class="icon-button menu-button"
        aria-label="Browser menu"
        aria-haspopup="menu"
        aria-expanded={browserMenuOpen}
        title="Browser menu"
        onclick={() => void toggleBrowserMenu()}
      >⋯</button>
      {#if browserMenuOpen}
        <div class="browser-menu-panel" role="menu" aria-label="Browser menu">
          <button role="menuitem" onclick={() => void newTabFromMenu()}>New tab</button>
          <button role="menuitem" onclick={() => void reopenClosedTab()}>
            Reopen closed tab (Ctrl+Shift+T)
          </button>
          {#if !privateMode}
            <button role="menuitem" onclick={() => void openBrowserWindow()}>New window</button>
            <button role="menuitem" onclick={() => void openPrivateWindow()}>New private window</button>
          {/if}
          <button role="menuitem" onclick={() => void openManager("bookmarks")}>Bookmarks</button>
          <button role="menuitem" onclick={() => void openManager("history")}>History</button>
          <button role="menuitem" onclick={() => void openManager("downloads")}>Downloads</button>
          <button role="menuitem" onclick={() => void openManager("extensions")}>User scripts</button>
          <button role="menuitem" onclick={() => void openManager("tab-groups")}>Tab groups</button>
          <button role="menuitem" onclick={() => void openManager("settings")}>Settings</button>
          <hr />
          <button role="menuitem" onclick={() => void printPage()}>Print… (Ctrl+P)</button>
          <button role="menuitem" onclick={() => void savePageAsPdf()}>Save as PDF…</button>
          <button role="menuitem" onclick={() => void toggleDevtools()}>Developer tools (F12)</button>
          <hr />
          <button role="menuitem" onclick={() => void openManager("privacy")}>Privacy settings</button>
        </div>
      {/if}
    </div>
  </nav>

  <div class="bookmark-bar" aria-label="Bookmarks bar">
    {#each bookmarksBar as bookmark (bookmark.id)}
      <button title={bookmark.url} onclick={() => void navigateFromLibrary(bookmark.url)}>
        <span>◆</span>{bookmark.title}
      </button>
    {:else}
      <span class="bookmark-bar-empty">Bookmarks you add to the bar will appear here</span>
    {/each}
  </div>

  {#if findOpen}
    <div class="find-bar" role="search" aria-label="Find in page">
      <input
        bind:this={findInput}
        bind:value={findQuery}
        aria-label="Find in page"
        placeholder="Find in page"
        autocomplete="off"
        spellcheck="false"
        oninput={scheduleFind}
        onkeydown={(event) => {
          if (event.key === "Enter") {
            event.preventDefault();
            void findInPage(event.shiftKey ? -1 : 1);
          } else if (event.key === "Escape") {
            event.preventDefault();
            event.stopPropagation();
            closeFind();
          }
        }}
      />
      <span class:error={findError} class="find-count" role="status">
        {findError || (findQuery ? `${findActiveMatchIndex > 0 ? findActiveMatchIndex : 0} of ${findMatchCount}` : "")}
      </span>
      <button
        class="icon-button find-nav"
        aria-label="Previous match"
        title="Previous match (Shift+Enter)"
        onclick={() => void findInPage(-1)}
      >↑</button>
      <button
        class="icon-button find-nav"
        aria-label="Next match"
        title="Next match (Enter)"
        onclick={() => void findInPage(1)}
      >↓</button>
      <button class="icon-button find-close" aria-label="Close find bar" title="Close (Escape)" onclick={closeFind}>
        ×
      </button>
    </div>
  {/if}

  <div class="content" bind:this={contentArea} aria-label="Web page content">
    {#if managerView}
      <LibraryComponent
        view={managerView}
        currentUrl={activeTab?.url ?? ""}
        currentTitle={activeTab?.title ?? ""}
        isPrivate={privateMode}
        tabs={tabs}
        activeTabId={activeTabId}
        tabGroups={tabGroups}
        onNavigate={(url) => void navigateFromLibrary(url)}
        onReload={() => void runAction("reload")}
        onClose={() => void closeManager()}
        onBookmarksChange={() => void refreshBookmarkBar()}
        onGroupsChange={() => void refreshTabGroups()}
      />
    {:else if homeTabIds.includes(activeTabId)}
      <Home
        bookmarks={bookmarksBar}
        onSearch={(query) => {
          address = query;
          void navigate();
        }}
        onNavigate={(url) => {
          address = url;
          void navigate();
        }}
      />
    {/if}
  </div>

  {#if message}
    <div class="notice" role="status">{message}</div>
  {/if}
</main>
