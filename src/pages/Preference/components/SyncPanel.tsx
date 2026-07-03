import { useMount } from "ahooks";
import { Button, Empty, Input, Switch, Tag } from "antd";
import type { TFunction } from "i18next";
import type { ChangeEvent, FC, ReactNode } from "react";
import { useEffect, useState } from "react";
import { useTranslation } from "react-i18next";
import {
  approveDevicePairing,
  type DiscoveredDevice,
  getSyncStatus,
  listDiscoveredDevices,
  listPairedDevices,
  type PairingSession,
  rejectDevicePairing,
  requestDevicePairing,
  revokePairedDevice,
  type SyncDevice,
  type SyncStatus,
  startPairingMode,
  triggerSyncNow,
  updateSyncSettings,
} from "@/commands";
import CustomIconButton from "@/components/CustomIconButton";
import { TAURI_EVENT } from "@/constants/events";
import { useTauriListen } from "@/hooks/useTauriListen";
import type { Settings, SyncSettings } from "@/types/settings";
import { cn } from "@/utils/cn";
import { getModalApi } from "@/utils/feedback";
import { log } from "@/utils/log";

interface SyncPanelProps {
  settings: Settings;
}

type LoadingAction =
  | "approve"
  | "discoverable"
  | "enable"
  | "name"
  | "pair"
  | "pairingMode"
  | "refresh"
  | "reject"
  | "revoke"
  | "sensitive"
  | "syncImages"
  | "syncText"
  | "syncNow"
  | null;

/**
 * LAN sync settings and device management surface.
 */
const SyncPanel: FC<SyncPanelProps> = (props) => {
  const { settings } = props;
  const { t } = useTranslation(["preferences", "common"]);
  const [status, setStatus] = useState<SyncStatus | null>(null);
  const [discoveredDevices, setDiscoveredDevices] = useState<
    DiscoveredDevice[]
  >([]);
  const [pairedDevices, setPairedDevices] = useState<SyncDevice[]>([]);
  const [pairingSessions, setPairingSessions] = useState<PairingSession[]>([]);
  const [deviceNameDraft, setDeviceNameDraft] = useState(
    settings.sync.deviceName,
  );
  const [loadingAction, setLoadingAction] = useState<LoadingAction>(null);
  const syncEnabled = settings.sync.enabled;

  useEffect(() => {
    setDeviceNameDraft(settings.sync.deviceName);
  }, [settings.sync.deviceName]);

  const refreshSyncData = async () => {
    setLoadingAction("refresh");

    try {
      const [nextStatus, nextDiscoveredDevices, nextPairedDevices] =
        await Promise.all([
          getSyncStatus(),
          listDiscoveredDevices(),
          listPairedDevices(),
        ]);

      setStatus(nextStatus);
      setDiscoveredDevices(nextDiscoveredDevices);
      setPairedDevices(nextPairedDevices);
    } catch (error) {
      log.warn("load sync preference data failed", error);
    } finally {
      setLoadingAction(null);
    }
  };

  useMount(async () => {
    await refreshSyncData();
  });

  useTauriListen<void>(TAURI_EVENT.SYNC_DEVICES_UPDATED, () => {
    void refreshSyncData();
  });

  useTauriListen<void>(TAURI_EVENT.SYNC_DISCOVERED_DEVICES_UPDATED, () => {
    void refreshSyncData();
  });

  useTauriListen<void>(TAURI_EVENT.SYNC_STATUS_UPDATED, () => {
    void refreshSyncData();
  });

  useTauriListen<PairingSession>(TAURI_EVENT.SYNC_PAIRING_UPDATED, (event) => {
    upsertPairingSession(event.payload);
    void refreshSyncData();
  });

  useTauriListen<PairingSession>(
    TAURI_EVENT.SYNC_PAIRING_REQUESTED,
    (event) => {
      upsertPairingSession(event.payload);
    },
  );

  const upsertPairingSession = (session: PairingSession) => {
    setPairingSessions((currentSessions) => {
      if (session.direction === "listening") {
        return [
          session,
          ...currentSessions.filter((item) => {
            return item.direction !== "listening";
          }),
        ].slice(0, 5);
      }

      const exists = currentSessions.some((item) => {
        return item.sessionId === session.sessionId;
      });

      if (!exists) {
        return [session, ...currentSessions].slice(0, 5);
      }

      return currentSessions.map((item) => {
        if (item.sessionId !== session.sessionId) return item;

        return session;
      });
    });
  };

  const updateSyncPatch = async (
    patch: Partial<SyncSettings>,
    action: LoadingAction,
  ) => {
    setLoadingAction(action);

    try {
      await updateSyncSettings(patch);
      await refreshSyncData();
    } finally {
      setLoadingAction(null);
    }
  };

  const handleEnabledChange = async (checked: boolean) => {
    await updateSyncPatch({ enabled: checked }, "enable");
  };

  const handleDiscoverableChange = async (checked: boolean) => {
    await updateSyncPatch({ discoverable: checked }, "discoverable");
  };

  const handleSyncTextChange = async (checked: boolean) => {
    await updateSyncPatch({ syncText: checked }, "syncText");
  };

  const handleSyncImagesChange = async (checked: boolean) => {
    await updateSyncPatch({ syncImages: checked }, "syncImages");
  };

  const handleSyncSensitiveChange = async (checked: boolean) => {
    await updateSyncPatch({ syncSensitive: checked }, "sensitive");
  };

  const handleDeviceNameChange = (event: ChangeEvent<HTMLInputElement>) => {
    setDeviceNameDraft(event.target.value);
  };

  const commitDeviceName = async () => {
    const nextName = deviceNameDraft.trim();
    if (!nextName) {
      setDeviceNameDraft(settings.sync.deviceName);
      return;
    }

    if (nextName === settings.sync.deviceName) return;

    await updateSyncPatch({ deviceName: nextName }, "name");
  };

  const handleDeviceNameBlur = () => {
    void commitDeviceName();
  };

  const handleDeviceNamePressEnter = () => {
    void commitDeviceName();
  };

  const handleRefreshClick = () => {
    void refreshSyncData();
  };

  const handleTriggerSync = async () => {
    setLoadingAction("syncNow");

    try {
      const nextStatus = await triggerSyncNow();
      setStatus(nextStatus);
    } finally {
      setLoadingAction(null);
    }
  };

  const handlePairDevice = async (device: DiscoveredDevice) => {
    setLoadingAction("pair");

    try {
      const session = await requestDevicePairing(device.deviceId);
      upsertPairingSession(session);
    } finally {
      setLoadingAction(null);
    }
  };

  const handleStartPairingMode = async () => {
    setLoadingAction("pairingMode");

    try {
      if (!settings.sync.discoverable) {
        await updateSyncSettings({ discoverable: true });
      }

      const session = await startPairingMode();
      upsertPairingSession(session);
      await refreshSyncData();
    } finally {
      setLoadingAction(null);
    }
  };

  const handleApprovePairing = async (session: PairingSession) => {
    setLoadingAction("approve");

    try {
      const nextSession = await approveDevicePairing({
        sessionId: session.sessionId,
        verificationCode: session.verificationCode ?? void 0,
      });
      upsertPairingSession(nextSession);
    } finally {
      setLoadingAction(null);
    }
  };

  const handleRejectPairing = async (session: PairingSession) => {
    setLoadingAction("reject");

    try {
      const nextSession = await rejectDevicePairing({
        sessionId: session.sessionId,
      });
      upsertPairingSession(nextSession);
    } finally {
      setLoadingAction(null);
    }
  };

  const confirmRevokeDevice = (device: SyncDevice) => {
    getModalApi().confirm({
      cancelText: t("common:actions.cancel"),
      centered: true,
      content: t("preferences:sync.revoke.content", {
        name: device.displayName,
      }),
      okButtonProps: { danger: true },
      okText: t("preferences:sync.revoke.ok"),
      onOk: async () => {
        setLoadingAction("revoke");

        try {
          await revokePairedDevice(device.deviceId);
          await refreshSyncData();
        } finally {
          setLoadingAction(null);
        }
      },
      title: t("preferences:sync.revoke.title"),
    });
  };

  return (
    <section className="relative scroll-mt-5 overflow-hidden rounded-2 border border-ant-border-secondary bg-ant-container">
      <div className="flex items-center justify-between gap-4 border-ant-split border-b bg-ant-container px-4 py-3.5">
        <div className="flex min-w-0 items-center gap-3">
          <span className="flex size-9 shrink-0 items-center justify-center text-ant-primary text-xl">
            <i aria-hidden="true" className="i-lucide:radio-tower" />
          </span>
          <div className="min-w-0">
            <h2 className="m-0 truncate font-semibold text-ant-text text-sm leading-tight">
              {t("preferences:schema.sections.syncDevices.title")}
            </h2>
          </div>
        </div>

        <div className="flex shrink-0 items-center gap-2">
          <StatusTag enabled={syncEnabled} />
          <CustomIconButton
            disabled={loadingAction !== null}
            icon={<i aria-hidden="true" className="i-lucide:refresh-cw" />}
            loading={loadingAction === "refresh"}
            onClick={handleRefreshClick}
            size="small"
            type="text"
          />
        </div>
      </div>

      <div className="divide-y divide-ant-split">
        <div className="grid gap-3 p-4 md:grid-cols-[1.2fr_1fr]">
          <div className="space-y-3">
            <SettingLine
              description={t("preferences:sync.controls.enabled.description")}
              icon="i-lucide:power"
              title={t("preferences:sync.controls.enabled.title")}
            >
              <Switch
                checked={syncEnabled}
                loading={loadingAction === "enable"}
                onChange={handleEnabledChange}
              />
            </SettingLine>

            <SettingLine
              description={t(
                "preferences:sync.controls.discoverable.description",
              )}
              disabled={!syncEnabled}
              icon="i-lucide:radar"
              title={t("preferences:sync.controls.discoverable.title")}
            >
              <Switch
                checked={settings.sync.discoverable}
                disabled={!syncEnabled}
                loading={loadingAction === "discoverable"}
                onChange={handleDiscoverableChange}
              />
            </SettingLine>

            <SettingLine
              description={t(
                "preferences:sync.controls.deviceName.description",
              )}
              disabled={!syncEnabled}
              icon="i-lucide:monitor"
              title={t("preferences:sync.controls.deviceName.title")}
            >
              <Input
                className="w-52"
                disabled={!syncEnabled}
                onBlur={handleDeviceNameBlur}
                onChange={handleDeviceNameChange}
                onPressEnter={handleDeviceNamePressEnter}
                placeholder={t(
                  "preferences:sync.controls.deviceName.placeholder",
                )}
                size="small"
                value={deviceNameDraft}
              />
            </SettingLine>
          </div>

          <div className="space-y-3">
            <SettingLine
              description={t("preferences:sync.controls.syncText.description")}
              disabled={!syncEnabled}
              icon="i-lucide:letter-text"
              title={t("preferences:sync.controls.syncText.title")}
            >
              <Switch
                checked={settings.sync.syncText}
                disabled={!syncEnabled}
                loading={loadingAction === "syncText"}
                onChange={handleSyncTextChange}
              />
            </SettingLine>

            <SettingLine
              description={t(
                "preferences:sync.controls.syncImages.description",
              )}
              disabled={!syncEnabled}
              icon="i-lucide:image"
              title={t("preferences:sync.controls.syncImages.title")}
            >
              <Switch
                checked={settings.sync.syncImages}
                disabled={!syncEnabled}
                loading={loadingAction === "syncImages"}
                onChange={handleSyncImagesChange}
              />
            </SettingLine>

            <SettingLine
              description={t(
                "preferences:sync.controls.syncSensitive.description",
              )}
              disabled={!syncEnabled}
              icon="i-lucide:key-round"
              title={t("preferences:sync.controls.syncSensitive.title")}
            >
              <Switch
                checked={settings.sync.syncSensitive}
                disabled={!syncEnabled}
                loading={loadingAction === "sensitive"}
                onChange={handleSyncSensitiveChange}
              />
            </SettingLine>
          </div>
        </div>

        <div className="grid gap-3 p-4 md:grid-cols-3">
          <Metric
            icon="i-lucide:fingerprint"
            label={t("preferences:sync.metrics.localDevice")}
            value={status?.localDeviceId ?? t("preferences:sync.metrics.none")}
          />
          <Metric
            icon="i-lucide:users"
            label={t("preferences:sync.metrics.paired")}
            value={String(status?.pairedDeviceCount ?? pairedDevices.length)}
          />
          <Metric
            icon="i-lucide:radar"
            label={t("preferences:sync.metrics.nearby")}
            value={String(
              status?.discoveredDeviceCount ?? discoveredDevices.length,
            )}
          />
        </div>

        <div className="flex flex-wrap items-center gap-2 p-4">
          <CustomIconButton
            disabled={!syncEnabled}
            icon={<i aria-hidden="true" className="i-lucide:scan-line" />}
            loading={loadingAction === "refresh"}
            onClick={handleRefreshClick}
          >
            {t("preferences:sync.actions.scan")}
          </CustomIconButton>
          <CustomIconButton
            disabled={!syncEnabled}
            icon={<i aria-hidden="true" className="i-lucide:badge-check" />}
            loading={loadingAction === "pairingMode"}
            onClick={handleStartPairingMode}
          >
            {t("preferences:sync.actions.pairingMode")}
          </CustomIconButton>
          <CustomIconButton
            disabled={!syncEnabled}
            icon={<i aria-hidden="true" className="i-lucide:refresh-cw" />}
            loading={loadingAction === "syncNow"}
            onClick={handleTriggerSync}
          >
            {t("preferences:sync.actions.syncNow")}
          </CustomIconButton>
        </div>

        <DeviceList
          devices={discoveredDevices}
          disabled={!syncEnabled}
          loading={loadingAction === "pair"}
          onPair={handlePairDevice}
        />

        <PairingSessionList
          loadingAction={loadingAction}
          onApprove={handleApprovePairing}
          onReject={handleRejectPairing}
          sessions={pairingSessions}
        />

        <PairedDeviceList
          devices={pairedDevices}
          loading={loadingAction === "revoke"}
          onRevoke={confirmRevokeDevice}
        />
      </div>
    </section>
  );
};

export default SyncPanel;

interface SettingLineProps {
  children: ReactNode;
  description: string;
  icon: string;
  title: string;
  disabled?: boolean;
}

const SettingLine: FC<SettingLineProps> = (props) => {
  const { children, description, disabled, icon, title } = props;

  return (
    <div
      className={cn(
        "flex min-h-14 items-center gap-3 rounded-1.5 bg-ant-fill-quaternary px-3 py-2",
        { "opacity-60": disabled },
      )}
    >
      <span className="flex size-7 shrink-0 items-center justify-center text-ant-tertiary text-lg">
        <i aria-hidden="true" className={icon} />
      </span>
      <div className="min-w-0 flex-1">
        <div className="font-medium text-ant-text text-sm leading-snug">
          {title}
        </div>
        <div className="mt-0.5 text-ant-tertiary text-xs leading-snug">
          {description}
        </div>
      </div>
      <div className="shrink-0">{children}</div>
    </div>
  );
};

interface MetricProps {
  icon: string;
  label: string;
  value: string;
}

const Metric: FC<MetricProps> = (props) => {
  const { icon, label, value } = props;

  return (
    <div className="flex min-w-0 items-center gap-3 rounded-1.5 bg-ant-fill-quaternary px-3 py-2">
      <span className="flex size-7 shrink-0 items-center justify-center text-ant-tertiary text-lg">
        <i aria-hidden="true" className={icon} />
      </span>
      <div className="min-w-0">
        <div className="text-ant-tertiary text-xs leading-snug">{label}</div>
        <div className="truncate font-medium text-ant-text text-sm leading-snug">
          {value}
        </div>
      </div>
    </div>
  );
};

interface StatusTagProps {
  enabled: boolean;
}

const StatusTag: FC<StatusTagProps> = (props) => {
  const { enabled } = props;
  const { t } = useTranslation("preferences");

  return (
    <Tag color={enabled ? "processing" : "default"}>
      {enabled ? t("sync.status.enabled") : t("sync.status.disabled")}
    </Tag>
  );
};

interface DeviceListProps {
  devices: DiscoveredDevice[];
  disabled: boolean;
  loading: boolean;
  onPair: (device: DiscoveredDevice) => Promise<void>;
}

const DeviceList: FC<DeviceListProps> = (props) => {
  const { devices, disabled, loading, onPair } = props;
  const { t } = useTranslation("preferences");

  return (
    <div className="p-4">
      <SectionTitle
        icon="i-lucide:radar"
        title={t("sync.nearby.title")}
        value={devices.length}
      />
      {devices.length === 0 ? (
        <Empty
          description={t("sync.nearby.empty")}
          image={Empty.PRESENTED_IMAGE_SIMPLE}
        />
      ) : (
        <div className="mt-3 divide-y divide-ant-split overflow-hidden rounded-1.5 border border-ant-border-secondary">
          {devices.map((device) => {
            const handlePair = () => {
              void onPair(device);
            };

            return (
              <div
                className="flex items-center gap-3 px-3 py-2.5"
                key={`${device.deviceId}-${device.instanceId}`}
              >
                <DeviceAvatar platform={device.platform} />
                <DeviceBody
                  description={device.address}
                  name={device.displayName}
                />
                <Tag>{platformLabel(t, device.platform)}</Tag>
                <Button
                  disabled={disabled}
                  loading={loading}
                  onClick={handlePair}
                  size="small"
                  type="primary"
                >
                  {t("sync.actions.pair")}
                </Button>
              </div>
            );
          })}
        </div>
      )}
    </div>
  );
};

interface PairingSessionListProps {
  loadingAction: LoadingAction;
  sessions: PairingSession[];
  onApprove: (session: PairingSession) => Promise<void>;
  onReject: (session: PairingSession) => Promise<void>;
}

const PairingSessionList: FC<PairingSessionListProps> = (props) => {
  const { loadingAction, sessions, onApprove, onReject } = props;
  const { t } = useTranslation("preferences");
  const listeningSession =
    sessions.find((session) => {
      return session.direction === "listening";
    }) ?? null;
  const peerSessions = sessions.filter((session) => {
    return session.direction !== "listening";
  });

  if (!listeningSession && peerSessions.length === 0) return null;

  return (
    <div className="p-4">
      <SectionTitle
        icon="i-lucide:badge-check"
        title={t("sync.pairing.title")}
        value={peerSessions.length + (listeningSession ? 1 : 0)}
      />
      <div className="mt-3 divide-y divide-ant-split overflow-hidden rounded-1.5 border border-ant-border-secondary">
        {listeningSession ? (
          <ListeningPairingSession session={listeningSession} />
        ) : null}
        {peerSessions.map((session) => {
          const handleApprove = () => {
            void onApprove(session);
          };
          const handleReject = () => {
            void onReject(session);
          };
          const closed =
            session.status === "rejected" ||
            session.status === "expired" ||
            session.status === "trusted";

          return (
            <div
              className="flex items-center gap-3 px-3 py-2.5"
              key={session.sessionId}
            >
              <DeviceAvatar platform={session.peerPlatform ?? "macos"} />
              <DeviceBody
                description={pairingDescription(t, session)}
                name={session.peerDisplayName ?? t("sync.device.unknown")}
              />
              <Tag>{t(`sync.pairing.status.${session.status}`)}</Tag>
              {session.verificationCode ? (
                <span className="rounded-1 bg-ant-fill-secondary px-2 py-1 font-mono text-ant-text text-sm">
                  {session.verificationCode}
                </span>
              ) : null}
              <Button
                disabled={closed}
                loading={loadingAction === "approve"}
                onClick={handleApprove}
                size="small"
                type="primary"
              >
                {t("sync.actions.approve")}
              </Button>
              <Button
                disabled={closed}
                loading={loadingAction === "reject"}
                onClick={handleReject}
                size="small"
              >
                {t("sync.actions.reject")}
              </Button>
            </div>
          );
        })}
      </div>
    </div>
  );
};

interface ListeningPairingSessionProps {
  session: PairingSession;
}

const ListeningPairingSession: FC<ListeningPairingSessionProps> = (props) => {
  const { session } = props;
  const { t } = useTranslation("preferences");

  return (
    <div className="flex items-center gap-3 px-3 py-2.5">
      <span className="flex size-8 shrink-0 items-center justify-center rounded-1.5 bg-ant-fill-secondary text-ant-tertiary text-lg">
        <i aria-hidden="true" className="i-lucide:badge-check" />
      </span>
      <DeviceBody
        description={t("sync.pairing.listeningDescription", {
          expiresAt: formatPairingExpiresAt(session.expiresAt),
        })}
        name={t("sync.pairing.listeningTitle")}
      />
      <Tag>{t(`sync.pairing.status.${session.status}`)}</Tag>
    </div>
  );
};

interface PairedDeviceListProps {
  devices: SyncDevice[];
  loading: boolean;
  onRevoke: (device: SyncDevice) => void;
}

const PairedDeviceList: FC<PairedDeviceListProps> = (props) => {
  const { devices, loading, onRevoke } = props;
  const { t } = useTranslation("preferences");

  return (
    <div className="p-4">
      <SectionTitle
        icon="i-lucide:shield-check"
        title={t("sync.paired.title")}
        value={devices.length}
      />
      {devices.length === 0 ? (
        <Empty
          description={t("sync.paired.empty")}
          image={Empty.PRESENTED_IMAGE_SIMPLE}
        />
      ) : (
        <div className="mt-3 divide-y divide-ant-split overflow-hidden rounded-1.5 border border-ant-border-secondary">
          {devices.map((device) => {
            const handleRevoke = () => {
              onRevoke(device);
            };

            return (
              <div
                className="flex items-center gap-3 px-3 py-2.5"
                key={device.deviceId}
              >
                <DeviceAvatar platform={device.platform} />
                <DeviceBody
                  description={device.deviceId}
                  name={device.displayName}
                />
                <Tag>{platformLabel(t, device.platform)}</Tag>
                <Button
                  danger
                  loading={loading}
                  onClick={handleRevoke}
                  size="small"
                >
                  {t("sync.actions.revoke")}
                </Button>
              </div>
            );
          })}
        </div>
      )}
    </div>
  );
};

interface SectionTitleProps {
  icon: string;
  title: string;
  value: number;
}

const SectionTitle: FC<SectionTitleProps> = (props) => {
  const { icon, title, value } = props;

  return (
    <div className="flex items-center gap-2 text-ant-text">
      <i aria-hidden="true" className={cn(icon, "text-ant-tertiary")} />
      <span className="font-medium text-sm">{title}</span>
      <Tag>{value}</Tag>
    </div>
  );
};

interface DeviceAvatarProps {
  platform: DiscoveredDevice["platform"];
}

const DeviceAvatar: FC<DeviceAvatarProps> = (props) => {
  const { platform } = props;

  return (
    <span className="flex size-8 shrink-0 items-center justify-center rounded-1.5 bg-ant-fill-secondary text-ant-tertiary text-lg">
      <i
        aria-hidden="true"
        className={
          platform === "windows" ? "i-lucide:monitor" : "i-lucide:laptop"
        }
      />
    </span>
  );
};

interface DeviceBodyProps {
  description: string;
  name: string;
}

const DeviceBody: FC<DeviceBodyProps> = (props) => {
  const { description, name } = props;

  return (
    <div className="min-w-0 flex-1">
      <div className="truncate font-medium text-ant-text text-sm leading-snug">
        {name}
      </div>
      <div className="truncate text-ant-tertiary text-xs leading-snug">
        {description}
      </div>
    </div>
  );
};

function platformLabel(
  t: TFunction<"preferences">,
  platform: DiscoveredDevice["platform"],
) {
  return t(`sync.platform.${platform}`);
}

function pairingDescription(
  t: TFunction<"preferences">,
  session: PairingSession,
) {
  if (session.verificationCode) {
    return t("sync.pairing.verify");
  }

  return t(`sync.pairing.direction.${session.direction}`);
}

function formatPairingExpiresAt(value: string) {
  const timestamp = Date.parse(value);
  if (Number.isNaN(timestamp)) return value;

  return new Date(timestamp).toLocaleTimeString([], {
    hour: "2-digit",
    minute: "2-digit",
  });
}
