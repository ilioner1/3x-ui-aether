import { useEffect } from 'react';
import { Link } from 'react-router';
import { useTranslation } from 'react-i18next';
import { ConfigProvider, Spin } from 'antd';
import {
  ApiOutlined,
  ClockCircleOutlined,
  DashboardOutlined,
  DatabaseOutlined,
  HddOutlined,
  ImportOutlined,
  PlusOutlined,
  SwapOutlined,
  TeamOutlined,
  ThunderboltOutlined,
} from '@ant-design/icons';

import { useStatusQuery } from '@/api/queries/useStatusQuery';
import { useClients } from '@/hooks/useClients';
import { useMediaQuery } from '@/hooks/useMediaQuery';
import { useTheme } from '@/hooks/useTheme';
import { isLimitedOwner } from '@/lib/panel-access';
import { SizeFormatter, TimeFormatter } from '@/utils';
import ThroughputCard from './ThroughputCard';
import { useOverviewHistory } from './useOverviewHistory';
import './IndexPage.css';

const XRAY_STATES: Record<string, string> = {
  running: 'pages.index.xrayStatusRunning',
  stop: 'pages.index.xrayStatusStop',
  error: 'pages.index.xrayStatusError',
};

export default function DelegatedOverview() {
  const { t, i18n } = useTranslation();
  const { status, fetched, fetchError, refresh } = useStatusQuery();
  const ready = fetched && !fetchError;
  const history = useOverviewHistory(status, ready, false);
  const { isMobile } = useMediaQuery();
  const { antdThemeConfig } = useTheme();
  const clientData = useClients();
  const { setQuery } = clientData;
  const numbers = new Intl.NumberFormat(i18n.language);
  const percent = (value: number) => numbers.format(Math.round(value)) + '%';
  const networkTraffic = ready
    ? SizeFormatter.sizeFormat(status.netTraffic.sent + status.netTraffic.recv)
    : '—';
  const clientCount = (value: number) =>
    clientData.fetched && !clientData.fetchError ? numbers.format(value) : '—';
  const health = [
    {
      label: t('pages.index.cpu'),
      icon: <DashboardOutlined aria-hidden />,
      value: status.cpu.percent,
      available: status.metricAvailable('cpu'),
    },
    {
      label: t('pages.index.memory'),
      icon: <DatabaseOutlined aria-hidden />,
      value: status.mem.percent,
      available: true,
    },
    {
      label: t('pages.index.storage'),
      icon: <HddOutlined aria-hidden />,
      value: status.disk.percent,
      available: true,
    },
  ];
  const metrics = isLimitedOwner
    ? [
        {
          label: t('menu.inbounds'),
          icon: <ImportOutlined aria-hidden />,
          value: clientCount(clientData.inbounds.length),
        },
        {
          label: t('delegated.enabledInbounds'),
          icon: <ApiOutlined aria-hidden />,
          value: clientCount(clientData.inbounds.filter((inbound) => inbound.enable).length),
        },
        {
          label: t('pages.index.connectionCount'),
          icon: <ThunderboltOutlined aria-hidden />,
          value: ready ? numbers.format(status.tcpCount + status.udpCount) : '—',
        },
        {
          label: t('delegated.interfaceTraffic'),
          icon: <SwapOutlined aria-hidden />,
          value: networkTraffic,
        },
      ]
    : [
        {
          label: t('clients'),
          icon: <TeamOutlined aria-hidden />,
          value: clientCount(clientData.summary.total),
        },
        {
          label: t('online'),
          icon: <ThunderboltOutlined aria-hidden />,
          value: clientCount(clientData.summary.onlineCount),
        },
        {
          label: t('subscription.active'),
          icon: <ApiOutlined aria-hidden />,
          value: clientCount(clientData.summary.active),
        },
        {
          label: t('delegated.interfaceTraffic'),
          icon: <SwapOutlined aria-hidden />,
          value: networkTraffic,
        },
      ];

  useEffect(() => {
    if (!isLimitedOwner) setQuery({ page: 1, pageSize: 5, sort: 'createdAt', order: 'descend' });
  }, [setQuery]);

  const previews = isLimitedOwner
    ? clientData.inbounds.slice(0, 5).map((inbound) => ({
        id: inbound.id,
        label: inbound.remark || inbound.tag,
        detail: inbound.protocol,
        enabled: inbound.enable,
      }))
    : clientData.clients.map((client) => ({
        id: client.email,
        label: client.comment || client.email,
        detail: SizeFormatter.sizeFormat((client.traffic?.up ?? 0) + (client.traffic?.down ?? 0)),
        enabled: client.enable ?? false,
      }));
  const previewPath = isLimitedOwner ? '/inbounds' : '/clients';
  const xrayRunning = status.xray.state === 'running';

  return (
    <ConfigProvider theme={antdThemeConfig}>
      <section className="dashboard delegated-dashboard">
        <div className="page-heading">
          <div>
            <h2>{t('delegated.overviewTitle')}</h2>
            <p>{t(isLimitedOwner ? 'delegated.ownerOverview' : 'delegated.adminOverview')}</p>
          </div>
          <div className="page-actions">
            <Link to="/clients" className="button button-primary">
              {isLimitedOwner ? <PlusOutlined aria-hidden /> : <TeamOutlined aria-hidden />}
              {t(isLimitedOwner ? 'pages.clients.addClients' : 'menu.clients')}
            </Link>
          </div>
        </div>

        <div className="metric-grid">
          {metrics.map((metric) => (
            <article className="surface metric-card" key={metric.label}>
              <span className="metric-icon" aria-hidden="true">
                {metric.icon}
              </span>
              <div className="metric-copy">
                <h3>{metric.label}</h3>
                <strong>{metric.value}</strong>
              </div>
            </article>
          ))}
        </div>

        <div className="dashboard-row dashboard-middle">
          {ready ? (
            <div className="delegated-throughput">
              <ThroughputCard
                status={status}
                up={history.series.netUp}
                down={history.series.netDown}
                labels={history.labels}
                isMobile={isMobile}
              />
            </div>
          ) : (
            <section className="surface empty" role="status">
              {fetchError ? (
                <>
                  <strong>{t('somethingWentWrong')}</strong>
                  <button type="button" className="button button-compact" onClick={refresh}>
                    {t('refresh')}
                  </button>
                </>
              ) : (
                <Spin aria-label={t('loading')} />
              )}
            </section>
          )}

          <section className="surface health-card">
            <div className="health-heading">
              <h3>{t('delegated.serverHealth')}</h3>
              <span className={xrayRunning && ready ? 'status status-success' : 'status'}>
                <i className="status-dot" aria-hidden="true" />
                {t(
                  ready
                    ? (XRAY_STATES[status.xray.state] ?? 'pages.index.xrayStatusUnknown')
                    : 'pages.index.xrayStatusUnknown',
                )}
              </span>
            </div>
            <dl className="health-list">
              {health.map((item) => (
                <div className="health-row" key={item.label}>
                  <dt>
                    {item.icon}
                    {item.label}
                  </dt>
                  <dd>
                    {ready && item.available ? (
                      <>
                        <progress
                          className="usage"
                          aria-label={item.label}
                          max={100}
                          value={item.value}
                        />
                        <span>{percent(item.value)}</span>
                      </>
                    ) : (
                      '—'
                    )}
                  </dd>
                </div>
              ))}
              <div className="health-row">
                <dt>
                  <ClockCircleOutlined aria-hidden />
                  {t('pages.index.uptime')}
                </dt>
                <dd>
                  {ready && status.metricAvailable('uptime')
                    ? TimeFormatter.formatSecond(status.uptime)
                    : '—'}
                </dd>
              </div>
              <div className="health-row">
                <dt>
                  <ApiOutlined aria-hidden />
                  Xray
                </dt>
                <dd>
                  <span className="chip">
                    {ready && status.xray.version ? status.xray.version : '—'}
                  </span>
                </dd>
              </div>
            </dl>
            {isLimitedOwner && ready && (status.publicIP.ipv4 || status.publicIP.ipv6) && (
              <details className="owner-ip-addresses">
                <summary>{t('pages.index.ipAddresses')}</summary>
                <div dir="ltr">
                  {status.publicIP.ipv4}
                  <br />
                  {status.publicIP.ipv6}
                </div>
              </details>
            )}
          </section>
        </div>

        <section className="surface recent-clients">
          <div className="section-heading">
            <h3>{t(isLimitedOwner ? 'menu.inbounds' : 'delegated.recentClients')}</h3>
            <Link to={previewPath} className="button button-compact">
              {t('delegated.viewAll')}
            </Link>
          </div>
          {!clientData.fetched ? (
            <div className="empty" role="status">
              {t('loading')}
            </div>
          ) : clientData.fetchError ? (
            <div className="empty" role="alert">
              {t('somethingWentWrong')}
              <button type="button" className="button button-compact" onClick={clientData.refresh}>
                {t('refresh')}
              </button>
            </div>
          ) : previews.length ? (
            <ul className="overview-records">
              {previews.map((record) => (
                <li key={record.id}>
                  <span className="avatar" aria-hidden="true">
                    {isLimitedOwner ? <ImportOutlined aria-hidden /> : <TeamOutlined aria-hidden />}
                  </span>
                  <strong dir="auto">{record.label}</strong>
                  <span className="muted">{record.detail}</span>
                  <span className={record.enabled ? 'status status-success' : 'status'}>
                    <i className="status-dot" aria-hidden="true" />
                    {t(record.enabled ? 'enabled' : 'disabled')}
                  </span>
                </li>
              ))}
            </ul>
          ) : (
            <p className="empty">{t('noData')}</p>
          )}
        </section>
      </section>
    </ConfigProvider>
  );
}
