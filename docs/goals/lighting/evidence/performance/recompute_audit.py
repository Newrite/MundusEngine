#!/usr/bin/env python3
"""Read-only audit of supplied frozen performance captures; never starts the engine.

Writes only to the selected output directory. Requires Python 3 + numpy.
Nearest-rank percentiles: sorted(x)[ceil(n*p)-1].
"""
from pathlib import Path
from collections import Counter, defaultdict
import bisect
import csv
import hashlib
import json
import math
import statistics
import numpy as np

import argparse
parser=argparse.ArgumentParser(description=__doc__)
parser.add_argument('--inputs', type=Path, required=True, help='Directory with extracted performance/ and coastal/ subdirectories')
parser.add_argument('--output', type=Path, default=Path.cwd()/'mundus-audit-output')
args=parser.parse_args()
BASE = args.inputs.resolve()
PERF = BASE / 'performance'
OUT = args.output.resolve()
OUT.mkdir(parents=True, exist_ok=True)

def readj(p):
    return json.loads(p.read_text(encoding='utf-8-sig'))

def readc(p):
    with p.open(encoding='utf-8-sig', newline='') as f:
        return list(csv.DictReader(f))

def quant(a):
    a = sorted(a)
    if not a:
        return {'n': 0}
    return {'n': len(a), **{f'p{round(p*100)}': a[math.ceil(len(a)*p)-1]
                            for p in [.5, .95, .99]}, 'max': a[-1]}

def writej(name, obj):
    (OUT / name).write_text(json.dumps(obj, indent=2, ensure_ascii=False) + '\n')

def writec(name, rows):
    if not rows:
        return
    keys = list(dict.fromkeys(k for r in rows for k in r))
    with (OUT / name).open('w', newline='', encoding='utf-8') as f:
        w = csv.DictWriter(f, fieldnames=keys)
        w.writeheader()
        w.writerows(rows)

def union_ticks(pairs):
    result = 0
    end = None
    for a,b in sorted(pairs):
        result += max(0,b-max(a, end if end is not None else a))
        end = max(b, end if end is not None else b)
    return result

def checked_summary(actual, reported):
    return all(k not in reported or abs(actual[k]-reported[k]) <= 0.000051
               for k in ['n', 'p50', 'p95', 'p99'])

audit = {'method': 'Read-only recomputation from archived files. No engine execution.',
         'quantiles': 'nearest rank: ceil(n*p)-1', 'manifests': {}}
for sub in ['performance', 'coastal']:
    manifest = readj(BASE / sub / 'MANIFEST.json')
    files = manifest if isinstance(manifest,list) else manifest['files']
    errors = []
    for item in files:
        rel = item.get('path',item.get('file'))
        data = (BASE/sub/rel).read_bytes()
        if ('bytes' in item and len(data)!=item['bytes']) or hashlib.sha256(data).hexdigest()!=item['sha256'].lower():
            errors.append(rel)
    audit['manifests'][sub] = {'entries': len(files), 'errors': errors}

# C3 proof: words and full semantic member multiset, not just source JSON claims.
proof_runs = [PERF/'shadow-c3'/x for x in ['proof-A-261123-010432-772', 'proof-B-261123-010458-396']]
depth = [np.fromfile(r/'c3-depth.f32', dtype='<u4') for r in proof_runs]
casters = [readj(r/'still.casters.json') for r in proof_runs]
members = [Counter(json.dumps(x,sort_keys=True,separators=(',',':')) for x in j[2]) for j in casters]
proof = {'words_A': len(depth[0]), 'words_B': len(depth[1]),
         'changed_words': int(np.count_nonzero(depth[0]!=depth[1])),
         'sha256': [hashlib.sha256(x.tobytes()).hexdigest() for x in depth],
         'full_member_multiset_equal': members[0]==members[1],
         'ordered_member_list_equal': casters[0][2]==casters[1][2], 'arms': {}}
for arm,r,j in zip(['A','B'],proof_runs,casters):
    obs = {'flight_row': j[0], 'members': len(j[2]),
           'kind_counts': dict(Counter(x['kind'] for x in j[2])),
           'instance_references': sum(x['instances'] for x in j[2]),
           'masked_members': sum(x['mask'] for x in j[2]),
           'masked_instance_references': sum(x['instances'] for x in j[2] if x['mask']),
           'log_observations': [x for x in (r/'viewer.stderr.log').read_text().splitlines()
                                if 'c3_still_physical ' in x or 'paired_mask_shadow ' in x or 'c3_depth_probe_issue ' in x],
           'cascade_workload': [x for x in readc(r/'route/shadow-cascade-workload.csv')
                                if x['flight_row']==str(j[0]) and x['record_type']=='view']}
    proof['arms'][arm] = obs
writej('c3_proof_recomputed.json',proof)

# Independent reconstruction of all reported C3 engine metrics in each hold.
metric_rows, per_frame_rows, pass_rows, c3_summaries = [], [], [], []
display_audit = []
for filename in ['native-ordinary-ab.json','native-ordinary-ba.json','native-passes-ba.json']:
    report = readj(PERF/'shadow-c3'/filename)
    for arm,d in report['timings_ms'].items():
        r = PERF/'shadow-c3'/d['run'].split('\\')[-1]
        hold = d['hold']
        f = readc(r/'route/flight.csv')
        timeline = {int(x['flight_row']):x for x in readc(r/'route/frame_timeline.csv') if x['record_type']=='frame'}
        gpu = {int(x['flight_row']):x for x in readc(r/'route/gpu_frame_timing.csv') if x['status']=='ok'}
        ids = [i for i in range(hold['first_row'],hold['last_row']+1) if float(f[i-1]['elapsed_ms'])>=hold['steady_start_ms']]
        values = defaultdict(list)
        for i in ids:
            tr,gr = timeline[i],gpu[i]
            vals = {'app': float(f[i-1]['frame_interval_ms']),
                    'gpu': (int(gr['end_tick'])-int(gr['begin_tick']))*float(gr['period_ns'])/1e6}
            for name,left,right in [('game','game_first_ns','game_after_last_ns'),
                                     ('render','render_before_extract_commands_ns','render_after_post_cleanup_ns'),
                                     ('before_graph','render_before_extract_commands_ns','graph_before_begin_ns'),
                                     ('graph_encode','graph_before_begin_ns','graph_before_submit_ns'),
                                     ('graph_submit','graph_before_submit_ns','graph_after_submit_set_ns')]:
                vals[name] = (int(tr[right])-int(tr[left]))/1e6
            for name,v in vals.items(): values[name].append(v)
            per_frame_rows.append({'series': filename, 'arm':arm,'run':r.name, 'flight_row':i,
                                   'elapsed_ms':f[i-1]['elapsed_ms'],**vals})
        for name,vs in values.items():
            actual, reported = quant(vs),d['metrics'].get(name,{})
            metric_rows.append({'series':filename,'arm':arm,'run':r.name,'metric':name,**actual,
                                'matches_reported':checked_summary(actual,reported) if reported else '',
                                'scope':'stated hold rows; first second excluded'})

        # PresentMon sensitivity uses launch-QPC as explicit approximate origin.
        # The exact engine/QPC wall anchors of original reducers are absent here.
        m = readj(r/'measurement.json')
        q = m['qpc_frequency']/1000
        origin = m['qpc_before_launch']/q
        p = readc(r/'process.csv')
        ts = [int(x['qpc_ticks'])/q for x in p]
        def focused(t):
            i = bisect.bisect_right(ts,t)
            return (0<i<len(ts) and ts[i]-ts[i-1]<2000 and
                    p[i-1]['viewer_is_foreground'].lower()=='true' and
                    p[i]['viewer_is_foreground'].lower()=='true')
        present = readc(r/'presentation.csv')
        sensitivity = {}
        for offset in [-50,-10,0,10,50]:
            good=[]
            for row in present:
                t=float(row['CPUStartQPCTimeInMs'])
                try: v=float(row['MsBetweenDisplayChange']);lat=float(row['MsUntilDisplayed'])
                except ValueError: continue
                if (int(row['ProcessID'])==m['process_id'] and v>0 and lat>0 and
                    m['qpc_before_launch']/q<=t<=m['qpc_after_observed_exit']/q and focused(t) and
                    hold['steady_start_ms']+offset<=t-origin<=hold['end_ms']+offset): good.append(v)
            sensitivity[str(offset)] = quant(good)
        display_audit.append({'series':filename,'arm':arm,'run':r.name,
                              'reported':d['metrics']['display'],
                              'approximate_origin': 'qpc_before_launch; exact original reducer anchor not included',
                              'offset_sensitivity_ms':sensitivity,
                              'focus_positive':sum(x['viewer_is_foreground'].lower()=='true' for x in p),
                              'focus_total':len(p),
                              'swapchains':dict(Counter(x['SwapChainAddress'] for x in present)),
                              'present_modes':dict(Counter(x['PresentMode'] for x in present)),
                              'non_viewer_rows':sum(int(x['ProcessID'])!=m['process_id'] for x in present)})

        if not (r/'route/gpu_pass_rows.csv').exists(): continue
        group=defaultdict(list);frame=defaultdict(lambda:defaultdict(list));outside=defaultdict(Counter)
        for x in readc(r/'route/gpu_pass_rows.csv'):
            if x['record']!='span' or x['status']!='ok' or int(x['flight_row']) not in ids:continue
            i=int(x['flight_row']);path=x['kind']+'/'+x['path']
            group[path].append(int(x['elapsed_ns'])/1e6)
            frame[i][path].append((int(x['begin_tick']),int(x['end_tick'])))
            gr=gpu[i]
            contained=int(gr['begin_tick'])<=int(x['begin_tick'])<=int(x['end_tick'])<=int(gr['end_tick'])
            outside[path]['inside_graph' if contained else 'outside_graph']+=1
        for name,vs in group.items():
            pass_rows.append({'series':filename,'arm':arm,'run':r.name,'path':name,**quant(vs),**dict(outside[name])})
        per_frame_cascade, per_frame_probe = [],[]
        for i,paths in frame.items():
            selected=[p for k,spans in paths.items() if 'shadow_directional_light_0_cascade_' in k for p in spans]
            probes=[p for k,spans in paths.items() if '/lightprobe_' in k for p in spans]
            per_frame_cascade.append(union_ticks(selected)/1e6)
            per_frame_probe.append(union_ticks(probes)/1e6)
        c3_key='render/render/per_view_shadow_pass/shadow_directional_light_0_cascade_3'
        actual=quant(group[c3_key])
        c3_summaries.append({'arm':arm,'run':r.name,'C3':actual,
                             'C3_matches_reported':checked_summary(actual,d['metrics'][c3_key]),
                             'C0_C3_per_frame_union':quant(per_frame_cascade),
                             'sum_of_individual_cascade_p95':sum(quant(v)['p95'] for k,v in group.items() if 'shadow_directional_light_0_cascade_' in k),
                             'lightprobe_pass_union_outside_graph':quant(per_frame_probe),
                             'outside_graph':{k:dict(v) for k,v in outside.items() if v['outside_graph']}})
writec('c3_engine_metrics_recomputed.csv',metric_rows)
writec('c3_engine_frames_recomputed.csv',per_frame_rows)
writec('c3_tagged_pass_metrics_recomputed.csv',pass_rows)
writej('c3_tagged_subsystem_summaries.json',c3_summaries)
writej('c3_presentmon_window_sensitivity.json',display_audit)
audit['C3_engine_report_matches'] = all(x['matches_reported'] is True for x in metric_rows if x['matches_reported']!='')
audit['C3_pass_report_matches'] = all(x['C3_matches_reported'] for x in c3_summaries)

# Four-arm CPU cut experiment, independently joined to raw phase marks/history.
comparison = readj(PERF/'camera/cpu-candidates/comparison-261123.json')
cut_rows=[]
for arm,run in comparison['runs'].items():
    r=PERF/'camera/cpu-candidates'/run.split('\\')[-1]
    phases={int(x['flight_row']):x for x in readc(r/'route/render_phase_timing.csv') if x['status']=='complete'}
    timeline={int(x['flight_row']):x for x in readc(r/'route/frame_timeline.csv') if x['record_type']=='frame'}
    history={int(x['flight_row']):x for x in readc(r/'route/mesh_transform_history.csv') if x['status']=='observed'}
    flight=readc(r/'route/flight.csv')
    for hold in comparison['holds']:
        if hold['hold']==1:continue
        i=hold['first_rows'][arm];p=phases[i];h=history[i];t=timeline[i]
        raw={'cut_render_before_graph':(int(p['graph_before_begin_ns'])-int(p['render_before_extract_commands_ns']))/1e6,
             'cut_prepare_meshes':(int(p['probe_create_views_ns'])-int(p['probe_prepare_meshes_ns']))/1e6,
             'cut_specialize':(int(p['probe_prepare_views_ns'])-int(p['probe_specialize_ns']))/1e6,
             'cut_queue':(int(p['probe_phase_sort_ns'])-int(p['probe_queue_ns']))/1e6,
             'cut_collector':int(h['collector_ns'])/1e6,
             'cut_graph_encode':(int(t['graph_before_submit_ns'])-int(t['graph_before_begin_ns']))/1e6,
             'cut_graph_submit':(int(t['graph_after_submit_set_ns'])-int(t['graph_before_submit_ns']))/1e6}
        skipped=int(h['parallel_skipped'])+int(h['queued_skipped'])
        occupied=int(h['parallel_occupied'])+int(h['queued_occupied'])
        raw.update({'occupied':occupied,'skipped':skipped,
                    'pushed':occupied-skipped,'new_slots':int(h['new_slots'])})
        reported=hold['times_ms'][arm]
        cut_rows.append({'arm':arm,'run':r.name,'hold':hold['hold'],'direction':hold['direction'],'flight_row':i,
                         'required':flight[i-1]['required'],'confirmed':flight[i-1]['confirmed'],
                         **raw,'near_cut_display_p99_reported':reported['near_cut_display_p99'],
                         'phase_matches_reported':all(abs(raw[k]-reported[k])<.000051 for k in raw if k in reported),
                         'transform_counts_match_reported':all(raw[k]==v for k,v in hold['transform_operations'][arm].items())})
writec('cpu_candidate_cuts_recomputed.csv',cut_rows)
audit['CPU_cut_phase_report_matches']=all(x['phase_matches_reported'] for x in cut_rows)
audit['CPU_cut_transform_counts_match_reported']=all(x['transform_counts_match_reported'] for x in cut_rows)

# TA1/M1 per-bin medians are archived, raw route associations are not.
matched=readc(PERF/'tracy/89a6dfd/TA1-vs-M1/matched-passes.csv')
reported=readj(PERF/'tracy/89a6dfd/TA1-vs-M1/pass-summary.json')
delta_rows=[]
for key in matched[0]:
    if not key.startswith('delta_'):continue
    name=key[len('delta_'):]
    vals=[float(x[key]) for x in matched]
    calc=quant(vals)
    delta_rows.append({'metric':name,**calc,'negative_bins':sum(x<0 for x in vals),
                       'zero_bins':sum(x==0 for x in vals),
                       'delta_arithmetic_consistent':all(abs(float(x['B_'+name])-float(x['A_'+name])-float(x[key]))<1e-10 for x in matched),
                       'matches_reported':checked_summary(calc,reported['paired_delta_ms'][name])})
writec('ta1_m1_bin_deltas_recomputed.csv',delta_rows)
audit['TA1_M1_bin_delta_report_matches']=all(x['matches_reported'] for x in delta_rows)

# Tracy CSV exports: GPU spans can be read independently, CPU names contain
# unquoted commas; recover the nine fixed trailing columns from the right.
cpu_export_notes=[];cpu_top_rows=[];gpu_top_rows=[]
for arm in ['TA1','M1']:
    r=PERF/'tracy/89a6dfd'/arm
    cp=(r/'tracy-cpu-aggregate.csv').read_text().splitlines();hdr=cp[0].split(',')
    parsed=[];malformed=0
    for line in cp[1:]:
        if len(next(csv.reader([line])))!=10:malformed+=1
        pieces=line.rsplit(',',9)
        item=dict(zip(hdr,pieces))
        for k in ['total_ns','total_perc','counts','mean_ns','min_ns','max_ns','std_ns']:
            item[k]=float(item[k])
        parsed.append(item)
    cpu_export_notes.append({'arm':arm,'rows':len(parsed),'rows_with_unquoted_commas':malformed,
                             'parse_method':'rsplit comma at most9 from right, then validate7 numeric fields',
                             'scope':'aggregate inclusive elapsed zones; overlap/nesting not removed; no CPU busy attribution'})
    for x in sorted(parsed,key=lambda x:x['total_ns'],reverse=True)[:30]:
        cpu_top_rows.append({'arm':arm,'name':x['name'],'source_file':x['src_file'],'source_line':x['src_line'],
                             'count':x['counts'],'total_ms':x['total_ns']/1e6,'mean_ms':x['mean_ns']/1e6,
                             'max_ms':x['max_ns']/1e6})
    groups=defaultdict(list)
    for row in readc(r/'tracy-gpu-zones.csv'):groups[row['name']].append(int(row['GPU execution time'])/1e6)
    for name,vals in groups.items():gpu_top_rows.append({'arm':arm,'name':name,**quant(vals),
                                                       'scope':'all exported spans, NOT focused route or matched bins'})
writej('tracy_export_parse_notes.json',cpu_export_notes)
writec('tracy_cpu_top_elapsed_zones.csv',cpu_top_rows)
writec('tracy_gpu_all_exported_zone_metrics.csv',gpu_top_rows)

# Recheck raw whole-capture PresentMon, leaving unavailable route filtering explicit.
native=readj(PERF/'traversal/native-summary-261122.json')
trav_rows=[]
for arm,d in native['arms'].items():
    r=PERF/'traversal'/d['run'].split('\\')[-1]
    m=readj(r/'measurement.json');rows=readc(r/'presentation.csv')
    vals=[float(x['MsBetweenDisplayChange']) for x in rows if int(x['ProcessID'])==m['process_id'] and x['MsBetweenDisplayChange'] not in ['','NA'] and float(x['MsBetweenDisplayChange'])>0]
    calc=quant(vals)
    trav_rows.append({'arm':arm,'run':r.name,'whole_capture_raw':calc,
                      'whole_capture_matches_reported':checked_summary(calc,d['display']['whole_capture_ms']),
                      'equal_position_engine_reported':d['equal_position_ms'],
                      'equal_position_display_reported':d['equal_position_display_ms'],
                      'scope':'raw PresentMon whole capture recomputed; engine/focus/bin associations from supplied summary only; route CSV absent'})
writej('traversal_validation.json',trav_rows)
audit['traversal_whole_capture_display_report_matches']=all(x['whole_capture_matches_reported'] for x in trav_rows)
writej('audit_recomputation_summary.json',audit)
print(json.dumps(audit,indent=2,ensure_ascii=False))
print('Wrote audit files:',len([x for x in OUT.iterdir() if x.is_file()]))
