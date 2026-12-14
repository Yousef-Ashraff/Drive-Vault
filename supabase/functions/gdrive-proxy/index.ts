// Supabase Edge Function: gdrive-proxy
// Securely bridges authenticated Drive Vault users to your Google Drive storage
// using OAuth Refresh Token stored ONLY in Supabase Edge Function Secrets.
// Mirrors the exact Drive Vault folder structure inside GDRIVE_ROOT_FOLDER_ID.
//
// Required Secrets (Supabase Dashboard -> Edge Functions -> Secrets):
//   GDRIVE_CLIENT_ID
//   GDRIVE_CLIENT_SECRET
//   GDRIVE_REFRESH_TOKEN
//   GDRIVE_ROOT_FOLDER_ID

const CORS_HEADERS = {
  "Access-Control-Allow-Origin": "*",
  "Access-Control-Allow-Headers": "authorization, x-client-info, apikey, content-type",
  "Access-Control-Allow-Methods": "POST, OPTIONS",
};

const FOLDER_MIME = "application/vnd.google-apps.folder";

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

async function getGoogleAccessToken(): Promise<string> {
  const clientId = Deno.env.get("GDRIVE_CLIENT_ID") ?? "";
  const clientSecret = Deno.env.get("GDRIVE_CLIENT_SECRET") ?? "";
  const refreshToken = Deno.env.get("GDRIVE_REFRESH_TOKEN") ?? "";

  if (!clientId || !clientSecret || !refreshToken) {
    throw new Error(
      "Missing Google Drive secrets (GDRIVE_CLIENT_ID, GDRIVE_CLIENT_SECRET, GDRIVE_REFRESH_TOKEN).",
    );
  }

  const body = new URLSearchParams({
    client_id: clientId,
    client_secret: clientSecret,
    refresh_token: refreshToken,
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

Deno.serve(async (req: Request) => {
  if (req.method === "OPTIONS") {
    return new Response("ok", { headers: CORS_HEADERS });
  }

  if (req.method !== "POST") {
    return jsonResp(405, { error: "Method not allowed. Use POST." });
  }

  try {
    // 1. Verify the caller is a signed-in Drive Vault user
    const isAuthed = await verifySupabaseUser(req.headers.get("Authorization"));
    if (!isAuthed) {
      return jsonResp(401, { error: "Unauthorized. Please sign in to Drive Vault." });
    }

    const payload = await req.json().catch(() => null);
    if (!payload || typeof payload.action !== "string") {
      return jsonResp(400, { error: "Missing 'action' in JSON body." });
    }

    const accessToken = await getGoogleAccessToken();
    const rawRoot = (Deno.env.get("GDRIVE_ROOT_FOLDER_ID") ?? "").trim();
    const rootFolderId = rawRoot
      .replace(/^.*\/folders\//, "")
      .split("?")[0]
      .split("/")[0]
      .trim();

    // 2. Action: ensure/create a folder (or nested folder path) on Google Drive
    if (payload.action === "create-folder") {
      const folderPath = String(payload.folder_path || "").trim();
      if (!folderPath) {
        return jsonResp(400, { error: "Missing 'folder_path'." });
      }
      const folderId = await ensureFolderPath(accessToken, rootFolderId, folderPath);
      return jsonResp(200, { folder_id: folderId });
    }

    // 3. Action: start a Google Drive resumable upload session inside the matching folder
    if (payload.action === "create-upload-url") {
      const fileName = String(payload.file_name || "file");
      const folderPath = String(payload.folder_path || "").trim();
      const contentType = String(payload.content_type || "application/octet-stream");

      const targetParentId = folderPath
        ? await ensureFolderPath(accessToken, rootFolderId, folderPath)
        : rootFolderId;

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
        return jsonResp(502, {
          error: `Google Drive upload init failed (${initResp.status}): ${errText}`,
        });
      }

      const uploadUrl = initResp.headers.get("Location");
      if (!uploadUrl) {
        return jsonResp(502, { error: "Google Drive did not return a resumable upload URL." });
      }
      return jsonResp(200, { upload_url: uploadUrl });
    }

    // 4. Action: download file bytes by Google Drive file ID
    if (payload.action === "download") {
      const fileId = String(payload.file_id || "").trim();
      if (!fileId) {
        return jsonResp(400, { error: "Missing 'file_id'." });
      }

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

    // 5. Action: delete one or more Google Drive files
    if (payload.action === "delete") {
      const ids: string[] = Array.isArray(payload.file_ids)
        ? payload.file_ids.map((x: unknown) => String(x)).filter(Boolean)
        : [];
      let deleted = 0;
      for (const fileId of ids) {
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

    // 6. Action: delete a folder from Google Drive root
    if (payload.action === "delete-folder") {
      const folderName = String(payload.folder_name || "").trim();
      if (!folderName) {
        return jsonResp(400, { error: "Missing 'folder_name'." });
      }
      const folderId = await findChildFolder(accessToken, rootFolderId, folderName);
      if (folderId) {
        await fetch(`https://www.googleapis.com/drive/v3/files/${encodeURIComponent(folderId)}`, {
          method: "DELETE",
          headers: { Authorization: `Bearer ${accessToken}` },
        });
      }
      return jsonResp(200, { deleted: Boolean(folderId) });
    }

    // 7. Action: read live Google Drive storage quota + Drive folder/account name
    if (payload.action === "quota" || payload.action === "info") {
      const aboutResp = await fetch(
        "https://www.googleapis.com/drive/v3/about?fields=storageQuota,user(displayName,emailAddress)",
        {
          headers: { Authorization: `Bearer ${accessToken}` },
        },
      );
      const aboutData = await aboutResp.json().catch(() => ({}));
      if (!aboutResp.ok) {
        return jsonResp(502, {
          error: `Google Drive quota check failed (${aboutResp.status}): ${JSON.stringify(aboutData)}`,
        });
      }

      let rootFolderName = "";
      if (rootFolderId) {
        const folderResp = await fetch(
          `https://www.googleapis.com/drive/v3/files/${encodeURIComponent(rootFolderId)}?fields=id,name`,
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
      return jsonResp(200, {
        used_bytes: usedBytes,
        limit_bytes: limitBytes,
        root_folder_name: rootFolderName,
        account_name: String(u.displayName || ""),
        account_email: String(u.emailAddress || ""),
      });
    }

    return jsonResp(400, { error: `Unknown action: ${payload.action}` });
  } catch (err) {
    return jsonResp(500, { error: err instanceof Error ? err.message : String(err) });
  }
});
