#!/usr/bin/env python3
"""Generates charts/multica-fleet/dashboards/portal.json (the portal's Grafana dashboard).
Usage: nix develop -c python3 dev/portal-dashboard.py"""
import json, os

DS = {"type": "prometheus", "uid": "${datasource}"}
SEL = 'job=~"$job"'
panels, y = [], 0
pid = 0


def nid():
    global pid
    pid += 1
    return pid


def row(title):
    global y
    panels.append({"type": "row", "title": title, "id": nid(), "collapsed": False,
                   "gridPos": {"h": 1, "w": 24, "x": 0, "y": y}, "panels": []})
    y += 1


def stat(title, expr, x, w=4, unit="short", desc=""):
    panels.append({"type": "stat", "title": title, "description": desc, "id": nid(), "datasource": DS,
                   "gridPos": {"h": 4, "w": w, "x": x, "y": y},
                   "fieldConfig": {"defaults": {"unit": unit, "color": {"mode": "thresholds"},
                                                "thresholds": {"mode": "absolute", "steps": [{"color": "green", "value": None}]}},
                                   "overrides": []},
                   "options": {"reduceOptions": {"calcs": ["lastNotNull"], "fields": "", "values": False},
                               "colorMode": "value", "graphMode": "area", "textMode": "auto"},
                   "targets": [{"refId": "A", "datasource": DS, "expr": expr, "instant": False}]})


def ts(title, targets, x, w=12, unit="short", desc="", stack=False):
    panels.append({"type": "timeseries", "title": title, "description": desc, "id": nid(), "datasource": DS,
                   "gridPos": {"h": 8, "w": w, "x": x, "y": y},
                   "fieldConfig": {"defaults": {"unit": unit, "custom": {
                       "drawStyle": "line", "lineWidth": 1, "fillOpacity": 10, "showPoints": "never",
                       "stacking": {"mode": "normal" if stack else "none", "group": "A"}}},
                       "overrides": []},
                   "options": {"legend": {"displayMode": "table", "placement": "right", "calcs": ["mean", "max"]},
                               "tooltip": {"mode": "multi", "sort": "desc"}},
                   "targets": [{"refId": chr(65 + i), "datasource": DS, "expr": e, "legendFormat": l}
                               for i, (e, l) in enumerate(targets)]})


def p95(metric, by):
    return f'histogram_quantile(0.95, sum by (le, {by}) (rate({metric}_bucket{{{SEL}}}[$__rate_interval])))'


H = "fleet_portal_http_request_duration_seconds"
M = "fleet_portal_multica_request_duration_seconds"
A = "fleet_portal_agent_request_duration_seconds"

row("Overview")
stat("Portal up", f'sum(up{{{SEL}}})', 0, desc="Scraped portal processes that answer.")
stat("Active users", f'sum(fleet_portal_active_users{{{SEL}}})', 4, desc="Users with a request in the last 15 minutes.")
stat("Open terminals", f'sum(fleet_portal_terminal_sessions{{{SEL}}})', 8)
stat("Requests", f'sum(rate({H}_count{{{SEL}}}[$__rate_interval]))', 12, unit="reqps")
stat("5xx ratio", f'sum(rate({H}_count{{{SEL},code=~"5.."}}[$__rate_interval])) / clamp_min(sum(rate({H}_count{{{SEL}}}[$__rate_interval])), 1e-9)',
     16, unit="percentunit")
stat("Logins (range)", f'sum(increase(fleet_portal_logins_total{{{SEL},result="success"}}[$__range]))', 20,
     desc="Successful logins in the selected time range.")
y += 4

row("Portal HTTP")
ts("Requests by route", [(f'sum by (route) (rate({H}_count{{{SEL}}}[$__rate_interval]))', "{{route}}")], 0, unit="reqps")
ts("p95 latency by route", [(p95(H, "route"), "{{route}}")], 12, unit="s",
   desc="Time until the response headers; streams and terminals not included.")
y += 8
ts("Responses by status code", [(f'sum by (code) (rate({H}_count{{{SEL}}}[$__rate_interval]))', "{{code}}")], 0,
   unit="reqps", stack=True)
ts("Errors by route (5xx)", [(f'sum by (route, code) (rate({H}_count{{{SEL},code=~"5.."}}[$__rate_interval]))', "{{route}} {{code}}")],
   12, unit="reqps")
y += 8

row("Logins and users")
ts("Logins by result", [(f'sum by (provider, result) (increase(fleet_portal_logins_total{{{SEL}}}[$__rate_interval]))', "{{provider}} {{result}}")],
   0, unit="short", stack=True, desc="success, denied (access rules), blocked (account), provider_error, expired (state cookie), failed (token exchange).")
ts("Active users and terminals", [(f'sum(fleet_portal_active_users{{{SEL}}})', "active users"),
                                  (f'sum(fleet_portal_terminal_sessions{{{SEL}}})', "open terminals"),
                                  (f'sum(increase(fleet_portal_terminal_sessions_total{{{SEL}}}[$__rate_interval]))', "terminals opened")], 12)
y += 8

row("Multica API")
ts("Calls by route and code", [(f'sum by (route, code) (rate({M}_count{{{SEL}}}[$__rate_interval]))', "{{route}} {{code}}")], 0, unit="reqps")
ts("p95 latency by route", [(p95(M, "route"), "{{route}}")], 12, unit="s")
y += 8
ts("Failed calls (non-2xx, timeout, unreachable)", [(f'sum by (route, code) (rate({M}_count{{{SEL},code!~"2.."}}[$__rate_interval]))', "{{route}} {{code}}")],
   0, w=24, unit="reqps")
y += 8

row("Machine fleet-agents")
ts("Calls by endpoint and code", [(f'sum by (endpoint, code) (rate({A}_count{{{SEL}}}[$__rate_interval]))', "{{endpoint}} {{code}}")], 0, unit="reqps")
ts("p95 latency by endpoint", [(p95(A, "endpoint"), "{{endpoint}}")], 12, unit="s")
y += 8
ts("Failed calls (non-2xx, timeout, unreachable)", [(f'sum by (endpoint, code) (rate({A}_count{{{SEL},code!~"2.."}}[$__rate_interval]))', "{{endpoint}} {{code}}")],
   0, unit="reqps")
ts("Kubernetes API errors shown to users", [(f'sum by (reason) (increase(fleet_portal_kube_errors_total{{{SEL}}}[$__rate_interval]))', "{{reason}}")],
   12, unit="short", desc="quota: an account limit was hit; unavailable: any other cluster API error.")
y += 8

dash = {
    "title": "multica-fleet portal", "uid": "multica-fleet-portal", "tags": ["multica-fleet"],
    "schemaVersion": 39, "version": 1, "editable": True, "graphTooltip": 1,
    "time": {"from": "now-6h", "to": "now"}, "refresh": "1m",
    "templating": {"list": [
        {"name": "datasource", "label": "Data source", "type": "datasource", "query": "prometheus",
         "current": {}, "hide": 0},
        {"name": "job", "label": "Job", "type": "query", "datasource": DS,
         "query": {"query": "label_values(fleet_portal_build_info, job)", "refId": "job"},
         "definition": "label_values(fleet_portal_build_info, job)",
         "includeAll": True, "multi": True, "current": {}, "refresh": 2, "hide": 0},
    ]},
    "annotations": {"list": []},
    "panels": panels,
}
out = os.path.join(os.path.dirname(__file__), "..", "charts", "multica-fleet", "dashboards", "portal.json")
with open(out, "w") as f:
    json.dump(dash, f, indent=2)
    f.write("\n")
