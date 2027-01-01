import type { QueryResult } from '@/types/server';

export type TmdbClientConfiguration = {
  ProviderEnabled: boolean;
  Configured?: boolean;
  IsTmdbEnabled: boolean;
  IsEnabled: boolean;
  Enabled: boolean;
  HasApiKey: boolean;
  HasProxy: boolean;
  ProxyUrl?: string | null;
  TmdbProxyUrl?: string | null;
};

export type TmdbLlmConfiguration = {
  Enabled: boolean;
  Configured: boolean;
  HasApiKey: boolean;
  ApiKeyHint?: string | null;
  BaseUrl: string;
  Model: string;
  HasProxy?: boolean;
  Proxy?: string | null;
  AuditCompleted: boolean;
  AuditStatus: 'idle' | 'running' | 'completed' | 'failed' | string;
};

export type DoubanClientConfiguration = {
  ProviderEnabled: boolean;
  Configured?: boolean;
  IsDoubanEnabled: boolean;
  IsEnabled: boolean;
  Enabled: boolean;
  HasCookie: boolean;
};

export type BangumiClientConfiguration = {
  ProviderEnabled: boolean;
  Configured?: boolean;
  Enabled: boolean;
  BaseUrl: string;
  HasProxySecret: boolean;
  HasAccessToken: boolean;
  UserAgent: string;
};

export type ApiKey = {
  Id: string;
  AccessToken: string;
  AppName: string;
  AppVersion: string;
  DeviceName: string;
  UserId: string;
  IsActive: boolean;
  DateCreated: string;
  DateLastActivity: string;
  UserName?: string | null;
};

export type ApiKeyQueryResult = QueryResult<ApiKey>;
