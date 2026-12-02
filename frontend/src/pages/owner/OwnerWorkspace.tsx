import { useEffect, useState } from 'react';
import { Alert, Button, Card, DatePicker, Form, Input, InputNumber, Select, Table, Tag, Typography } from 'antd';
import { useTranslation } from 'react-i18next';
import { SizeFormatter } from '@/utils';
import { InboundSpeedTag } from '@/pages/inbounds/list/InboundSpeedTag';
import { TRAFFIC_POLL_INTERVAL_S } from '@/lib/traffic/poll-interval';
import type { Dayjs } from 'dayjs';

type Inbound = { id: number; remark: string; tag: string; port: number; protocol: string; enable: boolean; up: number; down: number; speed?: { up: number; down: number } };
type ClientForm = { email: string; inboundIds: number[]; quota?: number; expires?: Dayjs };

async function request<T>(path: string, init?: RequestInit): Promise<T> {
  const response = await fetch(window.X_UI_BASE_PATH + 'owner/api/' + path, init);
  if (!response.ok) throw new Error(String(response.status));
  const result = await response.json();
  if (!result.success) throw new Error(result.msg);
  return result.obj as T;
}

function useInbounds(live = false) {
  const [rows, setRows] = useState<Inbound[]>([]);
  const [loading, setLoading] = useState(true);
  const [error, setError] = useState('');
  useEffect(() => {
    let active = true;
    let timer: number | undefined;
    let previous = new Map<number, Inbound>();
    let last = 0;
    async function refresh() {
      try {
        const data = await request<Inbound[]>('inbounds');
        if (!active) return;
        const now = performance.now();
        const seconds = (now - last) / 1000;
        const next = (data ?? []).map(row => {
          const old = previous.get(row.id);
          if (!old || seconds <= 0 || row.up < old.up || row.down < old.down) return row;
          return { ...row, speed: { up: (row.up-old.up)/seconds, down: (row.down-old.down)/seconds } };
        });
        setRows(next);
        setError('');
        previous = new Map(next.map(row => [row.id, row]));
        last = now;
      } catch (e) {
        if (active) { setError(String(e)); setRows([]); previous.clear(); }
      } finally {
        if (active) {
          setLoading(false);
          if (live) timer = window.setTimeout(refresh, TRAFFIC_POLL_INTERVAL_S * 1000);
        }
      }
    }
    void refresh();
    return () => { active = false; window.clearTimeout(timer); };
  }, [live]);
  return { rows, loading, error };
}

function useLabels() {
  const { i18n } = useTranslation();
  const fa = i18n.language?.startsWith('fa');
  return (en: string, persian: string) => fa ? persian : en;
}

export function OwnerInbounds() {
  const label = useLabels();
  const { rows, loading, error } = useInbounds(true);
  return <Card title={label('Inbounds','اینباندها')}>
    {error && <Alert type="error" message={error} />}
    <Table rowKey="id" dataSource={rows} loading={loading} scroll={{ x: 'max-content' }} columns={[
      { title: 'ID', dataIndex: 'id' },
      { title: label('Name','نام'), render: (_, r) => r.remark || r.tag },
      { title: label('Protocol','پروتکل'), dataIndex: 'protocol' },
      { title: label('Port','پورت'), dataIndex: 'port' },
      { title: label('Live speed','سرعت لحظه‌ای'), render: (_, r) => r.speed ? <InboundSpeedTag speed={r.speed} tableCell /> : '—' },
      { title: label('Uploaded','آپلود'), render: (_, r) => SizeFormatter.sizeFormat(r.up) },
      { title: label('Downloaded','دانلود'), render: (_, r) => SizeFormatter.sizeFormat(r.down) },
      { title: label('Total used','مصرف کل'), render: (_, r) => SizeFormatter.sizeFormat(r.up + r.down) },
      { title: label('Status','وضعیت'), render: (_, r) => <Tag color={r.enable ? 'green' : undefined}>{r.enable ? label('Enabled','فعال') : label('Disabled','غیرفعال')}</Tag> },
    ]} />
  </Card>;
}

export function OwnerClients() {
  const label = useLabels();
  const { rows, loading, error } = useInbounds();
  const [form] = Form.useForm<ClientForm>();
  const [saving, setSaving] = useState(false);
  const [failure, setFailure] = useState('');
  const [created, setCreated] = useState<{ email: string; url: string }>();
  async function create(values: ClientForm) {
    setSaving(true);
    setFailure('');
    setCreated(undefined);
    try {
      const csrf = await request<string>('csrf-token');
      const result = await request<{subscriptionUrl: string}>('clients/add', {
        method: 'POST', headers: { 'Content-Type': 'application/json', 'X-CSRF-Token': csrf },
        body: JSON.stringify({ email: values.email, inboundIds: values.inboundIds,
          totalGB: Math.round((values.quota ?? 0) * 1024 ** 3), expiryTime: values.expires?.endOf('day').valueOf() ?? 0 }),
      });
      setCreated({email: values.email, url: result.subscriptionUrl});
      form.resetFields();
    } catch (e) { setFailure(String(e)); }
    finally { setSaving(false); }
  }
  return <Card title={label('Add client','ساخت کلاینت')}>
    <Form form={form} layout="vertical" onFinish={create} style={{ maxWidth: 640 }}>
      <Form.Item name="email" label={label('Client name','نام کلاینت')} rules={[{required:true, whitespace:true}]}><Input maxLength={128} /></Form.Item>
      <Form.Item name="inboundIds" label={label('Inbounds','اینباندها')} rules={[{required:true}]}><Select mode="multiple" loading={loading} optionFilterProp="label" options={rows.map(r => ({value:r.id,label:(r.remark || r.tag) + ' (' + r.protocol + ':' + r.port + ')'}))} /></Form.Item>
      <Form.Item name="quota" label={label('Quota (GiB)','حجم (گیبی‌بایت)')}><InputNumber min={0} max={1000000} /></Form.Item>
      <Form.Item name="expires" label={label('Expiration date','تاریخ انقضا')}><DatePicker /></Form.Item>
      <Button htmlType="submit" type="primary" loading={saving} disabled={loading || !!error}>{label('Create client','ساخت کلاینت')}</Button>
    </Form>
    {(failure || error) && <Alert type="error" message={failure || error} />}
    {created && <Alert type="success" message={label('Client created','کلاینت ساخته شد') + ' · ' + created.email} description={created.url && <Typography.Text copyable>{created.url}</Typography.Text>} />}
  </Card>;
}
