// Supabase Edge Function: gdrive-proxy
// Securely bridges authenticated Drive Vault users to ONE OR MULTIPLE Google Drive
// accounts. Supports:
//   - Account #1 from env secrets (GDRIVE_CLIENT_ID / SECRET / REFRESH_TOKEN / ROOT_FOLDER_ID)
//   - Additional accounts from GDRIVE_ACCOUNTS JSON env secret
//   - Dynamic admin-added accounts stored in private `public.storage_accounts` table
//     (RLS enabled with zero public policies; accessed only via SUPABASE_SERVICE_ROLE_KEY)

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
  removable: boolean;
}

interface VerifiedUser {
  id: string;
  email: string;
  username: string;
  is_admin: boolean;
}

function cleanFolderId(raw: string): string {
  return raw
    .trim()
    .replace(/^.*\/folders\//, "")
    .split("?")[0]
    .split("/")[0]
    .trim();
}

function jsonResp(status: number, body: Record<string, unknown>): Response {
  return new Response(JSON.stringify(body), {
    status,
    headers: { ...CORS_HEADERS, "Content-Type": "application/json; charset=utf-8" },
  });
}

function getServiceHeaders(): { url: string; headers: Record<string, string> } | null {
  const url = (Deno.env.get("SUPABASE_URL") ?? "").trim().replace(/\/+$/, "");
  const serviceKey = (Deno.env.get("SUPABASE_SERVICE_ROLE_KEY") ?? "").trim();
  if (!url || !serviceKey) return null;
  return {
    url,
    headers: {
      apikey: serviceKey,
      Authorization: `Bearer ${serviceKey}`,
      "Content-Type": "application/json",
    },
  };
}

async function verifySupabaseUser(authHeader: string | null): Promise<VerifiedUser | null> {
  if (!authHeader || !authHeader.startsWith("Bearer ")) return null;
  const supabaseUrl = (Deno.env.get("SUPABASE_URL") ?? "").trim().replace(/\/+$/, "");
  const anonKey = (Deno.env.get("SUPABASE_ANON_KEY") ?? "").trim();
  if (!supabaseUrl || !anonKey) return null;

  const resp = await fetch(`${supabaseUrl}/auth/v1/user`, {
    headers: {
      apikey: anonKey,
      Authorization: authHeader,
    },
  });
  if (!resp.ok) return null;
  const userData = await resp.json().catch(() => null);
  if (!userData || !userData.id) return null;

  const userId = String(userData.id);
  const email = String(userData.email || "");
  let username = String(userData.user_metadata?.username || email.split("@")[0] || "user");
  let isAdmin = false;

  const svc = getServiceHeaders();
  if (svc) {
    const pResp = await fetch(
      `${svc.url}/rest/v1/profiles?id=eq.${encodeURIComponent(userId)}&select=username,is_admin&limit=1`,
      { headers: svc.headers },
    );
    if (pResp.ok) {
      const rows = await pResp.json().catch(() => []);
      if (Array.isArray(rows) && rows.length > 0) {
        if (rows[0].username) username = String(rows[0].username);
        isAdmin = Boolean(rows[0].is_admin);
      }
    }
  }

  return { id: userId, email, username, is_admin: isAdmin };
}

async function loadDriveAccounts(): Promise<DriveAccountConfig[]> {
  const accounts: DriveAccountConfig[] = [];
  const seenIds = new Set<string>();

  // 1. Optional GDRIVE_ACCOUNTS JSON env secret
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
              removable: false,
            });
          }
        }
      }
    } catch {
      // Ignore malformed JSON
    }
  }

  // 2. Legacy single-account env secrets -> Account "1"
  const cId = (Deno.env.get("GDRIVE_CLIENT_ID") ?? "").trim();
  const cSec = (Deno.env.get("GDRIVE_CLIENT_SECRET") ?? "").trim();
  const rTok = (Deno.env.get("GDRIVE_REFRESH_TOKEN") ?? "").trim();
  const rootId = cleanFolderId(Deno.env.get("GDRIVE_ROOT_FOLDER_ID") ?? "");
  if (cId && cSec && rTok && !seenIds.has("1")) {
    seenIds.add("1");
    accounts.unshift({
      id: "1",
      label: "Google Drive #1",
      client_id: cId,
      client_secret: cSec,
      refresh_token: rTok,
      root_folder_id: rootId,
      removable: false,
    });
  }

  // 3. Dynamic admin-added accounts from private public.storage_accounts table
  const svc = getServiceHeaders();
  if (svc) {
    try {
      const dbResp = await fetch(
        `${svc.url}/rest/v1/storage_accounts?select=id,label,client_id,client_secret,refresh_token,root_folder_id&order=created_at.asc`,
        { headers: svc.headers },
      );
      if (dbResp.ok) {
        const rows = await dbResp.json().catch(() => []);
        if (Array.isArray(rows)) {
          for (const row of rows) {
            const id = String(row.id || "").trim();
            const client_id = String(row.client_id || "").trim();
            const client_secret = String(row.client_secret || "").trim();
            const refresh_token = String(row.refresh_token || "").trim();
            const root_folder_id = cleanFolderId(String(row.root_folder_id || ""));
            const label = String(row.label || `Google Drive #${id}`).trim();
            if (id && client_id && client_secret && refresh_token && !seenIds.has(id)) {
              seenIds.add(id);
              accounts.push({
                id,
                label,
                client_id,
                client_secret,
                refresh_token,
                root_folder_id,
                removable: true,
              });
            }
          }
        }
      }
    } catch {
      // Non-fatal if storage_accounts table doesn't exist yet
    }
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

// In-memory isolate caches (persist across warm Edge Function invocations)
const OAUTH_TOKEN_CACHE = new Map<string, { token: string; expiresAt: number }>();
const FOLDER_ID_CACHE = new Map<string, string>();

function tokenCacheKey(account: DriveAccountConfig): string {
  const suffix = account.refresh_token.slice(-12);
  return `${account.id}::${suffix}`;
}

function folderCacheKey(accountId: string, rootFolderId: string, normPath: string): string {
  return `${accountId}::${rootFolderId}::${normPath}`;
}

function invalidateAccountFolderCache(accountId: string, topFolderName?: string) {
  const prefix = `${accountId}::`;
  const needle = topFolderName ? topFolderName.trim().toLowerCase() : "";
  for (const key of Array.from(FOLDER_ID_CACHE.keys())) {
    if (!key.startsWith(prefix)) continue;
    if (!needle) {
      FOLDER_ID_CACHE.delete(key);
      continue;
    }
    const parts = key.split("::");
    const pathPart = (parts[2] ?? "").toLowerCase();
    if (pathPart === needle || pathPart.startsWith(needle + "/")) {
      FOLDER_ID_CACHE.delete(key);
    }
  }
}

async function getGoogleAccessToken(
  account: DriveAccountConfig,
  forceRefresh = false,
): Promise<string> {
  const cKey = tokenCacheKey(account);
  if (!forceRefresh) {
    const cached = OAUTH_TOKEN_CACHE.get(cKey);
    if (cached && cached.expiresAt > Date.now()) {
      return cached.token;
    }
  }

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
    OAUTH_TOKEN_CACHE.delete(cKey);
    throw new Error(
      `Google OAuth token refresh failed (${resp.status}): ${data.error_description || data.error || "invalid refresh token or client credentials"}`,
    );
  }
  const expiresInSec = Number(data.expires_in || 3600);
  // Keep a 5-minute safety buffer before token expiry
  const ttlMs = Math.max(60, expiresInSec - 300) * 1000;
  OAUTH_TOKEN_CACHE.set(cKey, {
    token: data.access_token as string,
    expiresAt: Date.now() + ttlMs,
  });
  return data.access_token as string;
}

function classifyDriveApiError(status: number, errText: string): {
  httpStatus: number;
  quotaExceeded: boolean;
  rateLimited: boolean;
} {
  const lower = errText.toLowerCase();
  const storageFull =
    lower.includes("storagequotaexceeded") || lower.includes("insufficientstorage");
  const rateLimited =
    !storageFull &&
    (status === 429 ||
      lower.includes("userratelimitexceeded") ||
      lower.includes("ratelimitexceeded") ||
      lower.includes("quotaexceeded") ||
      lower.includes("backenderror"));
  if (storageFull) {
    return { httpStatus: 507, quotaExceeded: true, rateLimited: false };
  }
  if (rateLimited) {
    return { httpStatus: 429, quotaExceeded: false, rateLimited: true };
  }
  return { httpStatus: status, quotaExceeded: false, rateLimited: false };
}

function escapeDriveQuery(value: string): string {
  return value.replace(/\\/g, "\\\\").replace(/'/g, "\\'");
}

function normalizeText(input: string): string {
  let out = "";
  let prevSpace = true;
  for (const ch of input.trim()) {
    const code = ch.codePointAt(0) ?? 0;
    if ((code >= 0x064b && code <= 0x065f) || code === 0x0670 || code === 0x0640) {
      continue;
    }
    let mapped = ch;
    if (ch === "أ" || ch === "إ" || ch === "آ" || ch === "ٱ") mapped = "ا";
    else if (ch === "ة") mapped = "ه";
    else if (ch === "ى" || ch === "ئ") mapped = "ي";
    else if (ch === "ؤ") mapped = "و";

    const mCode = mapped.codePointAt(0) ?? 0;
    const isArabic = mCode >= 0x0600 && mCode <= 0x06ff;
    const isAlnum = /[\p{L}\p{N}]/u.test(mapped);
    if (isAlnum || isArabic) {
      out += mapped.toLowerCase();
      prevSpace = false;
    } else if (!prevSpace) {
      out += " ";
      prevSpace = true;
    }
  }
  return out.trim();
}

interface DriveChildItem {
  id: string;
  name: string;
  mimeType: string;
  size?: string;
  sha256Checksum?: string;
  createdTime?: string;
  modifiedTime?: string;
}

async function listDirectChildren(
  accessToken: string,
  parentId: string,
): Promise<DriveChildItem[]> {
  const results: DriveChildItem[] = [];
  let pageToken = "";
  const q = `'${escapeDriveQuery(parentId)}' in parents and trashed=false`;
  for (let page = 0; page < 20; page++) {
    const tokenParam = pageToken ? `&pageToken=${encodeURIComponent(pageToken)}` : "";
    const url =
      `https://www.googleapis.com/drive/v3/files?q=${encodeURIComponent(q)}` +
      `&fields=nextPageToken,files(id,name,mimeType,size,sha256Checksum,createdTime,modifiedTime)&pageSize=200${tokenParam}`;
    const resp = await fetch(url, {
      headers: { Authorization: `Bearer ${accessToken}` },
    });
    if (!resp.ok) break;
    const data = await resp.json().catch(() => ({}));
    if (Array.isArray(data.files)) {
      for (const f of data.files) {
        if (f && f.id && f.name) results.push(f as DriveChildItem);
      }
    }
    if (!data.nextPageToken) break;
    pageToken = String(data.nextPageToken);
  }
  return results;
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
  if (!resp.ok) return true;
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
  accountId: string,
  rootFolderId: string,
  folderPath: string,
  bypassCache = false,
): Promise<string> {
  const segments = folderPath
    .replace(/\\/g, "/")
    .split("/")
    .map((s) => s.trim())
    .filter(Boolean);

  if (!segments.length) return rootFolderId;

  const fullNorm = segments.join("/").toLowerCase();
  const fullKey = folderCacheKey(accountId, rootFolderId, fullNorm);
  if (!bypassCache) {
    const cachedFull = FOLDER_ID_CACHE.get(fullKey);
    if (cachedFull) return cachedFull;
  }

  let currentParent = rootFolderId;
  const built: string[] = [];
  for (const seg of segments) {
    built.push(seg.toLowerCase());
    const segKey = folderCacheKey(accountId, rootFolderId, built.join("/"));
    if (!bypassCache) {
      const cachedSeg = FOLDER_ID_CACHE.get(segKey);
      if (cachedSeg) {
        currentParent = cachedSeg;
        continue;
      }
    }
    const existing = await findChildFolder(accessToken, currentParent, seg);
    if (existing) {
      currentParent = existing;
    } else {
      currentParent = await createChildFolder(accessToken, currentParent, seg);
    }
    FOLDER_ID_CACHE.set(segKey, currentParent);
  }
  return currentParent;
}

async function fetchAccountQuota(account: DriveAccountConfig, verifyRootFolder = false) {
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
        removable: account.removable,
        ok: false,
        error: `Google Drive quota check failed (${aboutResp.status})`,
      };
    }

    let rootFolderName = "";
    if (account.root_folder_id) {
      const folderResp = await fetch(
        `https://www.googleapis.com/drive/v3/files/${encodeURIComponent(account.root_folder_id)}?fields=id,name,mimeType,trashed`,
        {
          headers: { Authorization: `Bearer ${accessToken}` },
        },
      );
      if (folderResp.ok) {
        const folderData = await folderResp.json().catch(() => ({}));
        if (verifyRootFolder && folderData.mimeType !== FOLDER_MIME) {
          return {
            id: account.id,
            label: account.label,
            root_folder_name: "",
            account_name: "",
            account_email: "",
            used_bytes: 0,
            limit_bytes: 0,
            free_bytes: 0,
            removable: account.removable,
            ok: false,
            error: "The provided Folder ID is not a Google Drive folder.",
          };
        }
        if (verifyRootFolder && folderData.trashed) {
          return {
            id: account.id,
            label: account.label,
            root_folder_name: "",
            account_name: "",
            account_email: "",
            used_bytes: 0,
            limit_bytes: 0,
            free_bytes: 0,
            removable: account.removable,
            ok: false,
            error: "The provided Google Drive folder is in Trash.",
          };
        }
        rootFolderName = String(folderData.name || "");
      } else if (verifyRootFolder) {
        return {
          id: account.id,
          label: account.label,
          root_folder_name: "",
          account_name: "",
          account_email: "",
          used_bytes: 0,
          limit_bytes: 0,
          free_bytes: 0,
          removable: account.removable,
          ok: false,
          error: `Folder ID '${account.root_folder_id}' was not found in this Google Drive account (HTTP ${folderResp.status}). Make sure you created the folder in the same Gmail account that generated the Refresh Token.`,
        };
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
      removable: account.removable,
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
      removable: account.removable,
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
    const user = await verifySupabaseUser(req.headers.get("Authorization"));
    if (!user) {
      return jsonResp(401, { error: "Unauthorized. Please sign in to Drive Vault." });
    }

    const payload = await req.json().catch(() => null);
    if (!payload || typeof payload.action !== "string") {
      return jsonResp(400, { error: "Missing 'action' in JSON body." });
    }

    // Admin status check (returns whether caller is admin + OAuth credentials for admins only)
    if (payload.action === "admin-status") {
      const defaultClientId = (Deno.env.get("GDRIVE_CLIENT_ID") ?? "").trim();
      const defaultClientSecret = (Deno.env.get("GDRIVE_CLIENT_SECRET") ?? "").trim();
      return jsonResp(200, {
        is_admin: user.is_admin,
        has_default_oauth: Boolean(defaultClientId && defaultClientSecret),
        default_client_id: user.is_admin ? defaultClientId : "",
        default_client_secret: user.is_admin ? defaultClientSecret : "",
      });
    }

    // Admin: verify & add a new Google Drive storage account
    if (payload.action === "admin-add-drive") {
      if (!user.is_admin) {
        return jsonResp(403, { error: "Admin permission required to add storage accounts." });
      }
      const svc = getServiceHeaders();
      if (!svc) {
        return jsonResp(500, { error: "Server service role key is not configured." });
      }

      const useDefaultOAuth = payload.use_default_oauth !== false;
      const clientId = useDefaultOAuth
        ? (Deno.env.get("GDRIVE_CLIENT_ID") ?? "").trim()
        : String(payload.client_id || "").trim();
      const clientSecret = useDefaultOAuth
        ? (Deno.env.get("GDRIVE_CLIENT_SECRET") ?? "").trim()
        : String(payload.client_secret || "").trim();
      const refreshToken = String(payload.refresh_token || "").trim();
      const rootFolderId = cleanFolderId(String(payload.root_folder_id || ""));
      const rawLabel = String(payload.label || "").trim();

      if (!clientId || !clientSecret) {
        return jsonResp(400, { error: "Google OAuth Client ID and Client Secret are required." });
      }
      if (!refreshToken) {
        return jsonResp(400, { error: "Please paste the Google OAuth Refresh Token (starts with 1//...)." });
      }
      if (!rootFolderId) {
        return jsonResp(400, { error: "Please enter the Google Drive Folder ID (or paste the folder URL)." });
      }

      const existing = await loadDriveAccounts();
      // Compute next numeric ID ("2", "3", ...)
      let maxNum = 1;
      for (const acc of existing) {
        const n = parseInt(acc.id, 10);
        if (!Number.isNaN(n) && n > maxNum) maxNum = n;
      }
      const nextId = String(maxNum + 1);
      const label = rawLabel || `Google Drive #${nextId}`;

      const candidate: DriveAccountConfig = {
        id: nextId,
        label,
        client_id: clientId,
        client_secret: clientSecret,
        refresh_token: refreshToken,
        root_folder_id: rootFolderId,
        removable: true,
      };

      // Live verification before saving!
      const check = await fetchAccountQuota(candidate, true);
      if (!check.ok) {
        return jsonResp(400, {
          error: check.error || "Could not connect to Google Drive with the provided credentials.",
        });
      }

      const insResp = await fetch(`${svc.url}/rest/v1/storage_accounts`, {
        method: "POST",
        headers: { ...svc.headers, Prefer: "return=representation" },
        body: JSON.stringify({
          id: nextId,
          label: check.root_folder_name || label,
          client_id: clientId,
          client_secret: clientSecret,
          refresh_token: refreshToken,
          root_folder_id: rootFolderId,
          added_by: user.username,
        }),
      });

      if (!insResp.ok) {
        const errText = await insResp.text();
        return jsonResp(500, { error: `Failed to save storage account: ${errText}` });
      }

      return jsonResp(200, {
        account: check,
        message: `Connected "${check.root_folder_name || label}" (${check.account_email || "Google Drive"}) successfully!`,
      });
    }

    // Admin: remove a dynamically added Google Drive storage account
    if (payload.action === "admin-remove-drive") {
      if (!user.is_admin) {
        return jsonResp(403, { error: "Admin permission required to remove storage accounts." });
      }
      const svc = getServiceHeaders();
      if (!svc) {
        return jsonResp(500, { error: "Server service role key is not configured." });
      }
      const accountId = String(payload.account_id || "").trim();
      if (!accountId || accountId === "1") {
        return jsonResp(400, { error: "Primary Google Drive #1 cannot be removed from here." });
      }

      // Check if any files are still stored on this Drive
      const prefix = `gdrive:${accountId}:`;
      const fResp = await fetch(
        `${svc.url}/rest/v1/files?storage_key=like.${encodeURIComponent(prefix + "*")}&select=id`,
        { headers: svc.headers },
      );
      if (fResp.ok) {
        const rows = await fResp.json().catch(() => []);
        if (Array.isArray(rows) && rows.length > 0) {
          return jsonResp(400, {
            error: `Cannot remove Google Drive #${accountId} because ${rows.length} file(s) are still stored on it. Delete those files first.`,
          });
        }
      }

      const delResp = await fetch(
        `${svc.url}/rest/v1/storage_accounts?id=eq.${encodeURIComponent(accountId)}`,
        { method: "DELETE", headers: svc.headers },
      );
      if (!delResp.ok) {
        const errText = await delResp.text();
        return jsonResp(500, { error: `Failed to remove storage account: ${errText}` });
      }
      return jsonResp(200, { removed: true, message: `Removed Google Drive #${accountId}.` });
    }

    // Members directory: all signed-in users can view; only admins can promote/remove
    if (payload.action === "admin-list-members") {
      const svc = getServiceHeaders();
      if (!svc) {
        return jsonResp(500, { error: "Server service role key is not configured." });
      }

      const [profResp, authResp] = await Promise.all([
        fetch(
          `${svc.url}/rest/v1/profiles?select=id,username,email,is_admin,created_at&order=created_at.asc`,
          { headers: svc.headers },
        ),
        fetch(`${svc.url}/auth/v1/admin/users?per_page=1000`, {
          headers: svc.headers,
        }).catch(() => null),
      ]);

      if (!profResp.ok) {
        const errText = await profResp.text();
        return jsonResp(500, { error: `Failed to load members: ${errText}` });
      }
      const profiles = await profResp.json().catch(() => []);
      const authUsersMap = new Map<
        string,
        { confirmed: boolean; banned: boolean; last_sign_in_at: string | null }
      >();

      if (authResp && authResp.ok) {
        const authData = await authResp.json().catch(() => ({}));
        const authUsers = Array.isArray(authData?.users) ? authData.users : [];
        for (const au of authUsers) {
          if (!au?.id) continue;
          const bannedUntil = au.banned_until ? Date.parse(String(au.banned_until)) : NaN;
          const isBanned = !Number.isNaN(bannedUntil) && bannedUntil > Date.now();
          const confirmed = Boolean(au.email_confirmed_at || au.confirmed_at);
          authUsersMap.set(String(au.id), {
            confirmed,
            banned: isBanned,
            last_sign_in_at: au.last_sign_in_at ? String(au.last_sign_in_at) : null,
          });
        }
      }

      const members = (Array.isArray(profiles) ? profiles : []).map((p: Record<string, unknown>) => {
        const id = String(p.id || "");
        const authInfo = authUsersMap.get(id);
        const isActive = authInfo ? authInfo.confirmed && !authInfo.banned : true;
        return {
          id,
          username: String(p.username || ""),
          email: String(p.email || ""),
          is_admin: Boolean(p.is_admin),
          is_active: isActive,
          is_self: id === user.id,
          created_at: p.created_at ? String(p.created_at) : "",
          last_sign_in_at: authInfo?.last_sign_in_at || "",
        };
      });

      return jsonResp(200, { members });
    }

    // Admin: promote an active member to admin or demote another admin
    if (payload.action === "admin-set-role") {
      if (!user.is_admin) {
        return jsonResp(403, { error: "Admin permission required to change member roles." });
      }
      const svc = getServiceHeaders();
      if (!svc) {
        return jsonResp(500, { error: "Server service role key is not configured." });
      }
      const targetUserId = String(payload.user_id || "").trim();
      const makeAdmin = Boolean(payload.is_admin);
      if (!targetUserId) {
        return jsonResp(400, { error: "Missing 'user_id'." });
      }
      if (targetUserId === user.id && !makeAdmin) {
        return jsonResp(400, { error: "You cannot remove your own admin role." });
      }

      // Verify target member exists
      const pResp = await fetch(
        `${svc.url}/rest/v1/profiles?id=eq.${encodeURIComponent(targetUserId)}&select=id,username,email,is_admin&limit=1`,
        { headers: svc.headers },
      );
      const pRows = pResp.ok ? await pResp.json().catch(() => []) : [];
      if (!Array.isArray(pRows) || pRows.length === 0) {
        return jsonResp(404, { error: "Member not found." });
      }
      const target = pRows[0];

      // When promoting, verify the member is active (confirmed & not banned)
      if (makeAdmin) {
        const auResp = await fetch(
          `${svc.url}/auth/v1/admin/users/${encodeURIComponent(targetUserId)}`,
          { headers: svc.headers },
        ).catch(() => null);
        if (auResp && auResp.ok) {
          const au = await auResp.json().catch(() => null);
          if (au) {
            const bannedUntil = au.banned_until ? Date.parse(String(au.banned_until)) : NaN;
            const isBanned = !Number.isNaN(bannedUntil) && bannedUntil > Date.now();
            const confirmed = Boolean(au.email_confirmed_at || au.confirmed_at);
            if (!confirmed || isBanned) {
              return jsonResp(400, {
                error: `Cannot promote "${target.username}" because this account is not active yet.`,
              });
            }
          }
        }
      }

      const patchResp = await fetch(
        `${svc.url}/rest/v1/profiles?id=eq.${encodeURIComponent(targetUserId)}`,
        {
          method: "PATCH",
          headers: svc.headers,
          body: JSON.stringify({ is_admin: makeAdmin }),
        },
      );
      if (!patchResp.ok) {
        const errText = await patchResp.text();
        return jsonResp(500, { error: `Failed to update role: ${errText}` });
      }

      return jsonResp(200, {
        ok: true,
        user_id: targetUserId,
        is_admin: makeAdmin,
        message: makeAdmin
          ? `Promoted "${target.username}" to Admin.`
          : `Removed Admin role from "${target.username}".`,
      });
    }

    // Admin: permanently remove a member account (cannot remove self)
    if (payload.action === "admin-remove-member") {
      if (!user.is_admin) {
        return jsonResp(403, { error: "Admin permission required to remove members." });
      }
      const svc = getServiceHeaders();
      if (!svc) {
        return jsonResp(500, { error: "Server service role key is not configured." });
      }
      const targetUserId = String(payload.user_id || "").trim();
      if (!targetUserId) {
        return jsonResp(400, { error: "Missing 'user_id'." });
      }
      if (targetUserId === user.id) {
        return jsonResp(400, { error: "You cannot remove your own account." });
      }

      const pResp = await fetch(
        `${svc.url}/rest/v1/profiles?id=eq.${encodeURIComponent(targetUserId)}&select=id,username,email&limit=1`,
        { headers: svc.headers },
      );
      const pRows = pResp.ok ? await pResp.json().catch(() => []) : [];
      const targetName =
        Array.isArray(pRows) && pRows[0]?.username ? String(pRows[0].username) : targetUserId;

      // Delete from Supabase Auth (cascades to profiles & recent_searches; preserves shared files/folders)
      const delAuthResp = await fetch(
        `${svc.url}/auth/v1/admin/users/${encodeURIComponent(targetUserId)}`,
        {
          method: "DELETE",
          headers: svc.headers,
        },
      );
      if (!delAuthResp.ok && delAuthResp.status !== 404) {
        const errText = await delAuthResp.text();
        return jsonResp(500, { error: `Failed to remove member from Auth: ${errText}` });
      }

      // Defensive cleanup of profiles row if still present
      await fetch(
        `${svc.url}/rest/v1/profiles?id=eq.${encodeURIComponent(targetUserId)}`,
        { method: "DELETE", headers: svc.headers },
      ).catch(() => {});

      return jsonResp(200, {
        ok: true,
        removed: true,
        user_id: targetUserId,
        message: `Removed member "${targetName}" permanently.`,
      });
    }

    const accounts = await loadDriveAccounts();
    if (!accounts.length) {
      return jsonResp(500, {
        error: "No Google Drive accounts configured.",
      });
    }

    if (payload.action === "list-quotas") {
      const results = await Promise.all(accounts.map((acc) => fetchAccountQuota(acc)));
      return jsonResp(200, { accounts: results });
    }

    if (payload.action === "sync-from-gdrive") {
      const svc = getServiceHeaders();
      if (!svc) {
        return jsonResp(500, { error: "Server service role key is not configured." });
      }

      // Load existing folders & files from Postgres
      const [foldersResp, filesResp] = await Promise.all([
        fetch(`${svc.url}/rest/v1/folders?select=id,name,normalized_name,storage_account_id,created_by`, {
          headers: svc.headers,
        }),
        fetch(`${svc.url}/rest/v1/files?select=id,folder_id,relative_in_folder,storage_key`, {
          headers: svc.headers,
        }),
      ]);

      const folderRows = foldersResp.ok ? await foldersResp.json().catch(() => []) : [];
      const fileRows = filesResp.ok ? await filesResp.json().catch(() => []) : [];

      const folderByNorm = new Map<
        string,
        { id: string; name: string; storage_account_id: string | null; created_by: string }
      >();
      if (Array.isArray(folderRows)) {
        for (const row of folderRows) {
          if (row.normalized_name && row.id) {
            folderByNorm.set(String(row.normalized_name), {
              id: String(row.id),
              name: String(row.name || ""),
              storage_account_id: row.storage_account_id ? String(row.storage_account_id) : null,
              created_by: String(row.created_by || ""),
            });
          }
        }
      }

      const existingStorageKeys = new Set<string>();
      const existingFolderRel = new Set<string>();
      if (Array.isArray(fileRows)) {
        for (const row of fileRows) {
          if (row.storage_key) existingStorageKeys.add(String(row.storage_key));
          if (row.folder_id && row.relative_in_folder) {
            existingFolderRel.add(
              `${row.folder_id}::${String(row.relative_in_folder).toLowerCase()}`,
            );
          }
        }
      }

      let syncedFolders = 0;
      let syncedFiles = 0;
      let accountsChecked = 0;

      for (const acc of accounts) {
        if (!acc.root_folder_id) continue;
        let accessToken: string;
        try {
          accessToken = await getGoogleAccessToken(acc);
        } catch {
          continue;
        }
        accountsChecked += 1;

        // Resolve human-readable account identity for metadata & audit trail
        const accMeta = await fetchAccountQuota(acc).catch(() => null);
        const identityParts: string[] = [];
        if (accMeta?.root_folder_name) identityParts.push(accMeta.root_folder_name);
        else if (acc.label) identityParts.push(acc.label);
        if (accMeta?.account_name && accMeta?.account_email) {
          identityParts.push(`${accMeta.account_name} <${accMeta.account_email}>`);
        } else if (accMeta?.account_email) {
          identityParts.push(accMeta.account_email);
        } else if (accMeta?.account_name) {
          identityParts.push(accMeta.account_name);
        }
        const syncActor = identityParts.length
          ? `Google Drive Sync (${identityParts.join(" — ")})`
          : `Google Drive Sync (Google Drive #${acc.id})`;
        const storageAccountKey = `gdrive:${acc.id}`;

        const rootChildren = await listDirectChildren(accessToken, acc.root_folder_id);
        for (const child of rootChildren) {
          if (child.mimeType !== FOLDER_MIME) continue;
          const folderName = child.name.trim();
          const norm = normalizeText(folderName);
          if (!folderName || !norm) continue;

          let folderEntry = folderByNorm.get(norm);
          if (!folderEntry) {
            const nowIso = new Date().toISOString();
            const createdIso = child.createdTime || nowIso;
            const modifiedIso = child.modifiedTime || createdIso;
            const insFolder = await fetch(`${svc.url}/rest/v1/folders`, {
              method: "POST",
              headers: { ...svc.headers, Prefer: "return=representation" },
              body: JSON.stringify({
                name: folderName,
                normalized_name: norm,
                storage_account_id: storageAccountKey,
                created_by: syncActor,
                created_at: createdIso,
                modified_by: syncActor,
                modified_at: modifiedIso,
              }),
            });
            if (insFolder.ok) {
              const inserted = await insFolder.json().catch(() => []);
              if (Array.isArray(inserted) && inserted[0]?.id) {
                folderEntry = {
                  id: String(inserted[0].id),
                  name: folderName,
                  storage_account_id: storageAccountKey,
                  created_by: syncActor,
                };
                folderByNorm.set(norm, folderEntry);
                syncedFolders += 1;

                await fetch(`${svc.url}/rest/v1/activity_log`, {
                  method: "POST",
                  headers: svc.headers,
                  body: JSON.stringify({
                    target_type: "folder",
                    target_id: folderEntry.id,
                    action: "Synced from Google Drive",
                    actor: syncActor,
                    details: `Discovered in ${identityParts.join(" — ") || `Google Drive #${acc.id}`}`,
                  }),
                }).catch(() => {});
              }
            }
          } else if (!folderEntry.storage_account_id || folderEntry.created_by === "Google Drive Sync") {
            // Backfill exact Drive account & actor for previously synced empty folders
            const patchBody: Record<string, unknown> = {};
            if (!folderEntry.storage_account_id) {
              patchBody.storage_account_id = storageAccountKey;
              folderEntry.storage_account_id = storageAccountKey;
            }
            if (folderEntry.created_by === "Google Drive Sync") {
              patchBody.created_by = syncActor;
              patchBody.modified_by = syncActor;
              folderEntry.created_by = syncActor;
            }
            await fetch(`${svc.url}/rest/v1/folders?id=eq.${encodeURIComponent(folderEntry.id)}`, {
              method: "PATCH",
              headers: svc.headers,
              body: JSON.stringify(patchBody),
            }).catch(() => {});
          }

          if (!folderEntry) continue;

          // Recursively scan files inside this Google Drive folder
          const queue: Array<{ gdId: string; prefix: string }> = [
            { gdId: child.id, prefix: "" },
          ];
          while (queue.length > 0) {
            const current = queue.shift()!;
            const items = await listDirectChildren(accessToken, current.gdId);
            for (const item of items) {
              if (item.mimeType === FOLDER_MIME) {
                const nextPrefix = current.prefix ? `${current.prefix}/${item.name}` : item.name;
                queue.push({ gdId: item.id, prefix: nextPrefix });
                continue;
              }
              // Skip native Google Docs/Sheets/Slides virtual docs (no binary size)
              if (item.mimeType.startsWith("application/vnd.google-apps.")) {
                continue;
              }

              const relInFolder = current.prefix ? `${current.prefix}/${item.name}` : item.name;
              const canonicalKey = `gdrive:${acc.id}:${item.id}`;
              const legacyKey = acc.id === "1" ? `gdrive:${item.id}` : "";
              const relLookup = `${folderEntry.id}::${relInFolder.toLowerCase()}`;

              if (
                existingStorageKeys.has(canonicalKey) ||
                (legacyKey && existingStorageKeys.has(legacyKey)) ||
                existingFolderRel.has(relLookup)
              ) {
                continue;
              }

              const dotIdx = item.name.lastIndexOf(".");
              const ext = dotIdx > 0 ? item.name.slice(dotIdx + 1).toLowerCase() : "";
              const sizeBytes = Number(item.size || 0);
              const nowIso = new Date().toISOString();
              const createdIso = item.createdTime || nowIso;
              const modifiedIso = item.modifiedTime || createdIso;

              const insFile = await fetch(`${svc.url}/rest/v1/files`, {
                method: "POST",
                headers: { ...svc.headers, Prefer: "return=representation" },
                body: JSON.stringify({
                  folder_id: folderEntry.id,
                  name: item.name,
                  relative_in_folder: relInFolder,
                  normalized_name: normalizeText(item.name),
                  storage_key: canonicalKey,
                  extension: ext,
                  size_bytes: Number.isFinite(sizeBytes) ? sizeBytes : 0,
                  sha256: item.sha256Checksum || "",
                  created_by: syncActor,
                  created_at: createdIso,
                  uploaded_by: syncActor,
                  uploaded_at: createdIso,
                  modified_by: syncActor,
                  modified_at: modifiedIso,
                }),
              });

              if (insFile.ok) {
                existingStorageKeys.add(canonicalKey);
                existingFolderRel.add(relLookup);
                syncedFiles += 1;
              }
            }
          }
        }
      }

      const message =
        syncedFolders === 0 && syncedFiles === 0
          ? "Already up to date with Google Drive."
          : `Synced ${syncedFolders} new folder(s) and ${syncedFiles} new file(s) from Google Drive.`;

      return jsonResp(200, {
        synced_folders: syncedFolders,
        synced_files: syncedFiles,
        accounts_checked: accountsChecked,
        message,
      });
    }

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
      const folderId = await ensureFolderPath(accessToken, target.id, target.root_folder_id, folderPath);
      return jsonResp(200, { folder_id: folderId, account_id: target.id });
    }

    if (payload.action === "create-upload-url") {
      const target = findAccount(accounts, payload.account_id);
      if (!target) {
        return jsonResp(404, { error: `Google Drive account '${payload.account_id}' not found.` });
      }
      const fileName = String(payload.file_name || "file");
      const folderPath = String(payload.folder_path || "").trim();
      const contentType = String(payload.content_type || "application/octet-stream");
      const rawFileSize = Number(payload.file_size);
      const hasFileSize = Number.isFinite(rawFileSize) && rawFileSize >= 0;

      const initResumable = async (forceRefreshToken: boolean, bypassFolderCache: boolean) => {
        const accessToken = await getGoogleAccessToken(target, forceRefreshToken);
        const targetParentId = folderPath
          ? await ensureFolderPath(
              accessToken,
              target.id,
              target.root_folder_id,
              folderPath,
              bypassFolderCache,
            )
          : target.root_folder_id;

        const metadata: Record<string, unknown> = { name: fileName };
        if (targetParentId) {
          metadata.parents = [targetParentId];
        }

        const headers: Record<string, string> = {
          Authorization: `Bearer ${accessToken}`,
          "Content-Type": "application/json; charset=UTF-8",
          "X-Upload-Content-Type": contentType,
        };
        if (hasFileSize) {
          headers["X-Upload-Content-Length"] = String(Math.floor(rawFileSize));
        }

        const initResp = await fetch(
          "https://www.googleapis.com/upload/drive/v3/files?uploadType=resumable&fields=id",
          {
            method: "POST",
            headers,
            body: JSON.stringify(metadata),
          },
        );
        return { initResp, targetParentId };
      };

      let { initResp, targetParentId } = await initResumable(false, false);

      // If cached access token expired early, force-refresh once
      if (initResp.status === 401) {
        OAUTH_TOKEN_CACHE.delete(tokenCacheKey(target));
        ({ initResp, targetParentId } = await initResumable(true, false));
      }

      // If a cached parent folder ID was deleted/moved externally, re-resolve once
      if (initResp.status === 404 && folderPath) {
        invalidateAccountFolderCache(target.id, folderPath.split("/")[0]);
        ({ initResp, targetParentId } = await initResumable(false, true));
      }

      if (!initResp.ok) {
        const errText = await initResp.text();
        const classified = classifyDriveApiError(initResp.status, errText);
        return jsonResp(classified.httpStatus, {
          error: `Google Drive upload init failed (${initResp.status}): ${errText}`,
          quota_exceeded: classified.quotaExceeded,
          rate_limited: classified.rateLimited,
        });
      }

      const uploadUrl = initResp.headers.get("Location");
      if (!uploadUrl) {
        return jsonResp(502, { error: "Google Drive did not return a resumable upload URL." });
      }
      return jsonResp(200, {
        upload_url: uploadUrl,
        account_id: target.id,
        parent_id: targetParentId,
      });
    }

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

    if (payload.action === "trash" || payload.action === "untrash") {
      const trashed = payload.action === "trash";
      const items: Array<{ account_id?: string; file_id: string }> = Array.isArray(payload.items)
        ? payload.items
        : Array.isArray(payload.file_ids)
          ? payload.file_ids.map((id: unknown) => ({
              account_id: payload.account_id || "1",
              file_id: String(id),
            }))
          : [];

      const tokenCache = new Map<string, string>();
      let updated = 0;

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
        const patchResp = await fetch(
          `https://www.googleapis.com/drive/v3/files/${encodeURIComponent(fileId)}`,
          {
            method: "PATCH",
            headers: {
              Authorization: `Bearer ${accessToken}`,
              "Content-Type": "application/json",
            },
            body: JSON.stringify({ trashed }),
          },
        );
        if (patchResp.ok || patchResp.status === 404) {
          updated += 1;
        }
      }
      return jsonResp(200, { updated, trashed });
    }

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
            invalidateAccountFolderCache(target.id, folderName);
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
