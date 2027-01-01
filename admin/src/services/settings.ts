import { request } from '@/services/http';
import type {
  ApiKeyQueryResult,
  BangumiClientConfiguration,
  DoubanClientConfiguration,
  TmdbClientConfiguration,
  TmdbLlmConfiguration
} from '@/types/settings';

export function tmdbClientConfiguration(token: string) {
  return request<TmdbClientConfiguration>('/Tmdb/ClientConfiguration', { token });
}

export function updateTmdbApiKey(token: string, apiKey: string) {
  return request<void>('/System/Configuration/TmdbApiKey', {
    method: 'POST',
    token,
    body: {
      TmdbApiKey: apiKey
    }
  });
}

export function updateTmdbProxyUrl(token: string, proxyUrl: string) {
  return request<void>('/System/Configuration/TmdbProxyUrl', {
    method: 'POST',
    token,
    body: {
      TmdbProxyUrl: proxyUrl
    }
  });
}

export function updateTmdbProviderEnabled(token: string, enabled: boolean) {
  return request<void>('/System/Configuration/TmdbEnabled', {
    method: 'POST',
    token,
    body: { Enabled: enabled }
  });
}

export function tmdbLlmConfiguration(token: string) {
  return request<TmdbLlmConfiguration>('/Tmdb/LlmConfiguration', { token });
}

export function updateTmdbLlmConfiguration(
  token: string,
  payload: {
    enabled: boolean;
    apiKey?: string | null;
    baseUrl: string;
    model: string;
    proxy?: string | null;
  }
) {
  return request<TmdbLlmConfiguration>('/System/Configuration/TmdbLlm', {
    method: 'POST',
    token,
    body: {
      Enabled: payload.enabled,
      ApiKey: payload.apiKey ?? null,
      BaseUrl: payload.baseUrl,
      Model: payload.model,
      Proxy: payload.proxy ?? ''
    }
  });
}

export function startTmdbLlmAudit(token: string) {
  return request<{ Status: string }>('/System/Configuration/TmdbLlm/Audit', {
    method: 'POST',
    token
  });
}

export function doubanClientConfiguration(token: string) {
  return request<DoubanClientConfiguration>('/Douban/ClientConfiguration', { token });
}

export function updateDoubanCookie(token: string, cookie: string) {
  return request<void>('/System/Configuration/DoubanCookie', {
    method: 'POST',
    token,
    body: {
      DoubanCookie: cookie
    }
  });
}

export function updateDoubanProviderEnabled(token: string, enabled: boolean) {
  return request<void>('/System/Configuration/DoubanEnabled', {
    method: 'POST',
    token,
    body: { Enabled: enabled }
  });
}

export function bangumiClientConfiguration(token: string) {
  return request<BangumiClientConfiguration>('/Bangumi/ClientConfiguration', { token });
}

export function updateBangumiConfiguration(
  token: string,
  payload: { baseUrl: string; proxySecret?: string | null; accessToken?: string | null }
) {
  return request<BangumiClientConfiguration>('/System/Configuration/Bangumi', {
    method: 'POST',
    token,
    body: {
      BaseUrl: payload.baseUrl,
      ProxySecret: payload.proxySecret ?? null,
      AccessToken: payload.accessToken ?? null
    }
  });
}

export function updateBangumiProviderEnabled(token: string, enabled: boolean) {
  return request<void>('/System/Configuration/BangumiEnabled', {
    method: 'POST',
    token,
    body: { Enabled: enabled }
  });
}

export function apiKeys(token: string) {
  return request<ApiKeyQueryResult>('/Auth/Keys', { token });
}

export function createApiKey(token: string, appName: string) {
  return request<void>(`/Auth/Keys?app=${encodeURIComponent(appName)}`, {
    method: 'POST',
    token
  });
}

export function deleteApiKey(token: string, accessToken: string) {
  return request<void>(`/Auth/Keys/${encodeURIComponent(accessToken)}`, {
    method: 'DELETE',
    token
  });
}
