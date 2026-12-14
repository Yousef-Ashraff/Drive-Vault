// Supabase Edge Function: gdrive-proxy
// Securely bridges authenticated Drive Vault users to ONE OR MULTIPLE Google Drive
// accounts using OAuth Refresh Tokens stored ONLY in Supabase Edge Function Secrets.
//
// Single-account setup (backward compatible — automatically loaded as Account "1"):
//   GDRIVE_CLIENT_ID
//   GDRIVE_CLIENT_SECRET
//   GDRIVE_REFRESH_TOKEN
//   GDRIVE_ROOT_FOLDER_ID
//
// Multi-account setup (optional — add as many 15 GB Google Drive accounts as you want):
//   GDRIVE_ACCOUNTS = JSON array, e.g.:
//   [
//     {
//       "id": "1",
//       "label": "Drive #1",
//       "client_id": "...",
//       "client_secret": "...",
//       "refresh_token": "1//...",
//       "root_folder_id": "..."
//     },
//     {
//       "id": "2",
//       "label": "Drive #2",
//       "client_id": "...",
//       "client_secret": "...",
//       "refresh_token": "1//...",
//       "root_folder_id": "..."
//     }
//   ]

const CORS_HEADERS = {
  "Access-Control-Allow-Origin": "*",
  "Access-Control-Allow-Headers": "authorization, x-client-info, apikey, content-type",
  "Access-Control-Allow-Methods": "POST, OPTIONS",
};

const FOLDER_MIME = "application/vnd.google-apps.folder";

interface DriveAccountConfig {
  id: string;
  label: string;
  client_id: string;
  client_secret: string;
  refresh_token: string;
  root_folder_id: string;
}

function cleanFolderId(raw: string): string {
  return raw
    .trim()
    .replace(/^.*\/folders\//, "")
    .split("?")[0]
    .split("/")[0]
    .trim();
}

function loadDriveAccounts(): DriveAccountConfig[] {
  const accounts: DriveAccountConfig[] = [];
  const seenIds = new Set<string>();

  const multiRaw = (Deno.env.get("GDRIVE_ACCOUNTS") ?? "").trim();
  if (multiRaw) {
    try {
      const parsed = JSON.parse(multiRaw);
      if (Array.isArray(parsed)) {
        for (let i = 0; i < parsed.length; i++) {
          const item = parsed[i] || {};
          const id = String(item.id || i + 1).trim();
          const client_id = String(item.client_id || "").trim();
          const client_secret = String(item.client_secret || "").trim();
          const refresh_token = String(item.refresh_token || "").trim();
          const root_folder_id = cleanFolderId(String(item.root_folder_id || ""));
          const label = String(item.label || `Google Drive #${id}`).trim();
          if (id && client_id && client_secret && refresh_token && !seenIds.has(id)) {
            seenIds.add(id);
            accounts.push({
              id,
              label,
              client_id,
              client_secret,
              refresh_token,
              root_folder_id,
            });
          }
        }
      }
    } catch {
      // Ignore malformed JSON; fall through to legacy single-account secrets
    }
  }

  // Backward-compatible single-account secrets -> Account "1"
  const cId = (Deno.env.get("GDRIVE_CLIENT_ID") ?? "").trim();
  const cSec = (Deno.env.get("GDRIVE_CLIENT_SECRET") ?? "").trim();
  const rTok = (Deno.env.get("GDRIVE_REFRESH_TOKEN") ?? "").trim();
  const rootId = cleanFolderId(Deno.env.get("GDRIVE_ROOT_FOLDER_ID") ?? "");
  if (cId && cSec && rTok && !seenIds.has("1")) {
    accounts.unshift({
      id: "1",
      label: "Google Drive #1",
      client_id: cId,
      client_secret: cSec,
      refresh_token: rTok,
      root_folder_id: rootId,
    });
  }

  return accounts;
}

function findAccount(
  accounts: DriveAccountConfig[],
  accountId?: string | null,
): DriveAccountConfig | null {
  if (!accounts.length) return null;
  const wanted = (accountId ?? "").trim();
  if (!wanted) return accounts[0];
  return accounts.find((a) => a.id === wanted) ?? null;
}

function jsonResp(status: number, body: Record<string, unknown>): Response {
  return new Response(JSON.stringify(body), {
    status,
    headers: { ...CORS_HEADERS, "Content-Type": "application/json; charset=utf-8" },
  });
}

async function verifySupabaseUser(authHeader: string | null): Promise<boolean> {
  if (!authHeader || !authHeader.startsWith("Bearer ")) return false;
  const supabaseUrl = Deno.env.get("SUPABASE_URL") ?? "";
  const anonKey = Deno.env.get("SUPABASE_ANON_KEY") ?? "";
  if (!supabaseUrl || !anonKey) return false;

  const resp = await fetch(`${supabaseUrl}/auth/v1/user`, {
    headers: {
      apikey: anonKey,
      Authorization: authHeader,
    },
  });
  return resp.ok;
}

async function getGoogleAccessToken(account: DriveAccountConfig): Promise<string> {
  const body = new URLSearchParams({
    client_id: account.client_id,
    client_secret: account.client_secret,
    refresh_token: account.refresh_token,
    grant_type: "refresh_token",
  });

  const resp = await fetch("https://oauth2.googleapis.com/token", {
    method: "POST",
    headers: { "Content-Type": "application/x-www-form-urlencoded" },
    body,
  });

  const data = await resp.json().catch(() => ({}));
  if (!resp.ok || !data.access_token) {
    throw new Error(
      `Google OAuth token refresh failed (${resp.status}): ${data.error_description || data.error || "unknown error"}`,
    );
  }
  return data.access_token as string;
}

function escapeDriveQuery(value: string): string {
  return value.replace(/\\/g, "\\\\").replace(/'/g, "\\'");
}

async function findChildFolder(
  accessToken: string,
  parentId: string,
  folderName: string,
): Promise<string | null> {
  const safeName = escapeDriveQuery(folderName);
  const parentClause = parentId
    ? `'${escapeDriveQuery(parentId)}' in parents and `
    : "'root' in parents and ";
  const q = `${parentClause}mimeType='${FOLDER_MIME}' and name='${safeName}' and trashed=false`;
  const url = `https://www.googleapis.com/drive/v3/files?q=${encodeURIComponent(q)}&fields=files(id,name)&pageSize=1`;

  const resp = await fetch(url, {
    headers: { Authorization: `Bearer ${accessToken}` },
  });
  if (!resp.ok) {
    const errText = await resp.text();
    throw new Error(`Google Drive folder lookup failed (${resp.status}): ${errText}`);
  }
  const data = await resp.json().catch(() => ({}));
  const files = Array.isArray(data.files) ? data.files : [];
  return files.length > 0 && files[0].id ? String(files[0].id) : null;
}

async function folderHasChildren(accessToken: string, folderId: string): Promise<boolean> {
  const q = `'${escapeDriveQuery(folderId)}' in parents and trashed=false`;
  const url = `https://www.googleapis.com/drive/v3/files?q=${encodeURIComponent(q)}&fields=files(id)&pageSize=1`;
  const resp = await fetch(url, {
    headers: { Authorization: `Bearer ${accessToken}` },
  });
  if (!resp.ok) return true; // Conservative: assume non-empty if check fails
  const data = await resp.json().catch(() => ({}));
  const files = Array.isArray(data.files) ? data.files : [];
  return files.length > 0;
}

async function createChildFolder(
  accessToken: string,
  parentId: string,
  folderName: string,
): Promise<string> {
  const metadata: Record<string, unknown> = {
    name: folderName,
    mimeType: FOLDER_MIME,
  };
  if (parentId) {
    metadata.parents = [parentId];
  }

  const resp = await fetch("https://www.googleapis.com/drive/v3/files?fields=id", {
    method: "POST",
    headers: {
      Authorization: `Bearer ${accessToken}`,
      "Content-Type": "application/json; charset=UTF-8",
    },
    body: JSON.stringify(metadata),
  });
  if (!resp.ok) {
    const errText = await resp.text();
    throw new Error(`Google Drive folder create failed (${resp.status}): ${errText}`);
  }
  const data = await resp.json().catch(() => ({}));
  if (!data.id) {
    throw new Error("Google Drive did not return a folder ID.");
  }
  return String(data.id);
}

async function ensureFolderPath(
  accessToken: string,
  rootFolderId: string,
  folderPath: string,
): Promise<string> {
  const segments = folderPath
    .replace(/\\/g, "/")
    .split("/")
    .map((s) => s.trim())
    .filter(Boolean);

  let currentParent = rootFolderId;
  for (const seg of segments) {
    const existing = await findChildFolder(accessToken, currentParent, seg);
    if (existing) {
      currentParent = existing;
    } else {
      currentParent = await createChildFolder(accessToken, currentParent, seg);
    }
  }
  return currentParent;
}

async function fetchAccountQuota(account: DriveAccountConfig) {
  try {
    const accessToken = await getGoogleAccessToken(account);
    const aboutResp = await fetch(
      "https://www.googleapis.com/drive/v3/about?fields=storageQuota,user(displayName,emailAddress)",
      {
        headers: { Authorization: `Bearer ${accessToken}` },
      },
    );
    const aboutData = await aboutResp.json().catch(() => ({}));
    if (!aboutResp.ok) {
      return {
        id: account.id,
        label: account.label,
        root_folder_name: "",
        account_name: "",
        account_email: "",
        used_bytes: 0,
        limit_bytes: 0,
        free_bytes: 0,
        ok: false,
        error: `Google Drive quota check failed (${aboutResp.status})`,
      };
    }

    let rootFolderName = "";
    if (account.root_folder_id) {
      const folderResp = await fetch(
        `https://www.googleapis.com/drive/v3/files/${encodeURIComponent(account.root_folder_id)}?fields=id,name`,
        {
          headers: { Authorization: `Bearer ${accessToken}` },
        },
      );
      if (folderResp.ok) {
        const folderData = await folderResp.json().catch(() => ({}));
        rootFolderName = String(folderData.name || "");
      }
    }

    const q = aboutData.storageQuota || {};
    const u = aboutData.user || {};
    const usedBytes = Number(q.usage || 0);
    const limitBytes = Number(q.limit || 15 * 1024 * 1024 * 1024);
    const freeBytes = Math.max(0, limitBytes - usedBytes);

    return {
      id: account.id,
      label: rootFolderName || account.label,
      root_folder_name: rootFolderName,
      account_name: String(u.displayName || ""),
      account_email: String(u.emailAddress || ""),
      used_bytes: usedBytes,
      limit_bytes: limitBytes,
      free_bytes: freeBytes,
      ok: true,
      error: null,
    };
  } catch (err) {
    return {
      id: account.id,
      label: account.label,
      root_folder_name: "",
      account_name: "",
      account_email: "",
      used_bytes: 0,
      limit_bytes: 0,
      free_bytes: 0,
      ok: false,
      error: err instanceof Error ? err.message : String(err),
    };
  }
}

Deno.serve(async (req: Request) => {
  if (req.method === "OPTIONS") {
    return new Response("ok", { headers: CORS_HEADERS });
  }

  if (req.method !== "POST") {
    return jsonResp(405, { error: "Method not allowed. Use POST." });
  }

  try {
    const isAuthed = await verifySupabaseUser(req.headers.get("Authorization"));
    if (!isAuthed) {
      return jsonResp(401, { error: "Unauthorized. Please sign in to Drive Vault." });
    }

    const payload = await req.json().catch(() => null);
    if (!payload || typeof payload.action !== "string") {
      return jsonResp(400, { error: "Missing 'action' in JSON body." });
    }

    const accounts = loadDriveAccounts();
    if (!accounts.length) {
      return jsonResp(500, {
        error: "No Google Drive accounts configured in Supabase Edge Function Secrets.",
      });
    }

    // 1. List live quotas & names for ALL configured Google Drive accounts
    if (payload.action === "list-quotas") {
      const results = await Promise.all(accounts.map((acc) => fetchAccountQuota(acc)));
      return jsonResp(200, { accounts: results });
    }

    // Backward-compatible single-account quota / info
    if (payload.action === "quota" || payload.action === "info") {
      const target = findAccount(accounts, payload.account_id);
      if (!target) {
        return jsonResp(404, { error: `Google Drive account '${payload.account_id}' not found.` });
      }
      const q = await fetchAccountQuota(target);
      if (!q.ok) {
        return jsonResp(502, { error: q.error || "Quota check failed." });
      }
      return jsonResp(200, q as unknown as Record<string, unknown>);
    }

    // 2. Create / ensure a folder on a specific account
    if (payload.action === "create-folder") {
      const target = findAccount(accounts, payload.account_id);
      if (!target) {
        return jsonResp(404, { error: `Google Drive account '${payload.account_id}' not found.` });
      }
      const folderPath = String(payload.folder_path || "").trim();
      if (!folderPath) {
        return jsonResp(400, { error: "Missing 'folder_path'." });
      }
      const accessToken = await getGoogleAccessToken(target);
      const folderId = await ensureFolderPath(accessToken, target.root_folder_id, folderPath);
      return jsonResp(200, { folder_id: folderId, account_id: target.id });
    }

    // 3. Start a resumable upload session on a specific Google Drive account
    if (payload.action === "create-upload-url") {
      const target = findAccount(accounts, payload.account_id);
      if (!target) {
        return jsonResp(404, { error: `Google Drive account '${payload.account_id}' not found.` });
      }
      const fileName = String(payload.file_name || "file");
      const folderPath = String(payload.folder_path || "").trim();
      const contentType = String(payload.content_type || "application/octet-stream");
      const accessToken = await getGoogleAccessToken(target);

      const targetParentId = folderPath
        ? await ensureFolderPath(accessToken, target.root_folder_id, folderPath)
        : target.root_folder_id;

      const metadata: Record<string, unknown> = { name: fileName };
      if (targetParentId) {
        metadata.parents = [targetParentId];
      }

      const initResp = await fetch(
        "https://www.googleapis.com/upload/drive/v3/files?uploadType=resumable&fields=id",
        {
          method: "POST",
          headers: {
            Authorization: `Bearer ${accessToken}`,
            "Content-Type": "application/json; charset=UTF-8",
            "X-Upload-Content-Type": contentType,
          },
          body: JSON.stringify(metadata),
        },
      );

      if (!initResp.ok) {
        const errText = await initResp.text();
        const quotaExceeded =
          errText.includes("storageQuotaExceeded") || errText.includes("quotaExceeded");
        return jsonResp(quotaExceeded ? 507 : initResp.status, {
          error: `Google Drive upload init failed (${initResp.status}): ${errText}`,
          quota_exceeded: quotaExceeded,
        });
      }

      const uploadUrl = initResp.headers.get("Location");
      if (!uploadUrl) {
        return jsonResp(502, { error: "Google Drive did not return a resumable upload URL." });
      }
      return jsonResp(200, { upload_url: uploadUrl, account_id: target.id });
    }

    // 4. Download file bytes from its specific Google Drive account
    if (payload.action === "download") {
      const target = findAccount(accounts, payload.account_id);
      if (!target) {
        return jsonResp(404, { error: `Google Drive account '${payload.account_id}' not found.` });
      }
      const fileId = String(payload.file_id || "").trim();
      if (!fileId) {
        return jsonResp(400, { error: "Missing 'file_id'." });
      }
      const accessToken = await getGoogleAccessToken(target);
      const dlResp = await fetch(
        `https://www.googleapis.com/drive/v3/files/${encodeURIComponent(fileId)}?alt=media`,
        {
          headers: { Authorization: `Bearer ${accessToken}` },
        },
      );

      if (!dlResp.ok) {
        const errText = await dlResp.text();
        return jsonResp(dlResp.status, {
          error: `Google Drive download failed (${dlResp.status}): ${errText}`,
        });
      }

      return new Response(dlResp.body, {
        status: 200,
        headers: {
          ...CORS_HEADERS,
          "Content-Type": dlResp.headers.get("Content-Type") || "application/octet-stream",
        },
      });
    }

    // 5. Delete files across one or multiple accounts
    if (payload.action === "delete") {
      const items: Array<{ account_id?: string; file_id: string }> = Array.isArray(payload.items)
        ? payload.items
        : Array.isArray(payload.file_ids)
          ? payload.file_ids.map((id: unknown) => ({
              account_id: payload.account_id || "1",
              file_id: String(id),
            }))
          : [];

      const tokenCache = new Map<string, string>();
      let deleted = 0;

      for (const item of items) {
        const fileId = String(item.file_id || "").trim();
        if (!fileId) continue;
        const target = findAccount(accounts, item.account_id);
        if (!target) continue;
        let accessToken = tokenCache.get(target.id);
        if (!accessToken) {
          try {
            accessToken = await getGoogleAccessToken(target);
            tokenCache.set(target.id, accessToken);
          } catch {
            continue;
          }
        }
        const delResp = await fetch(
          `https://www.googleapis.com/drive/v3/files/${encodeURIComponent(fileId)}`,
          {
            method: "DELETE",
            headers: { Authorization: `Bearer ${accessToken}` },
          },
        );
        if (delResp.ok || delResp.status === 404) {
          deleted += 1;
        }
      }
      return jsonResp(200, { deleted });
    }

    // 6. Delete a folder on a specific account (or all accounts when account_id === "*")
    // Supports only_if_empty: true for safe empty-folder cleanup during migration!
    if (payload.action === "delete-folder") {
      const folderName = String(payload.folder_name || "").trim();
      if (!folderName) {
        return jsonResp(400, { error: "Missing 'folder_name'." });
      }
      const onlyIfEmpty = Boolean(payload.only_if_empty);
      const targets =
        payload.account_id === "*"
          ? accounts
          : (() => {
              const found = findAccount(accounts, payload.account_id);
              return found ? [found] : [];
            })();

      let deletedCount = 0;
      for (const target of targets) {
        try {
          const accessToken = await getGoogleAccessToken(target);
          const folderId = await findChildFolder(accessToken, target.root_folder_id, folderName);
          if (!folderId) continue;
          if (onlyIfEmpty) {
            const hasKids = await folderHasChildren(accessToken, folderId);
            if (hasKids) continue;
          }
          const delResp = await fetch(
            `https://www.googleapis.com/drive/v3/files/${encodeURIComponent(folderId)}`,
            {
              method: "DELETE",
              headers: { Authorization: `Bearer ${accessToken}` },
            },
          );
          if (delResp.ok || delResp.status === 404) {
            deletedCount += 1;
          }
        } catch {
          // Continue cleaning other accounts
        }
      }
      return jsonResp(200, { deleted: deletedCount });
    }

    return jsonResp(400, { error: `Unknown action: ${payload.action}` });
  } catch (err) {
    return jsonResp(500, { error: err instanceof Error ? err.message : String(err) });
  }
});
