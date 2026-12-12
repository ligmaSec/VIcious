#!/usr/bin/env python3
"""Launcher configuration regression tests. No Wine or game is started."""
import os
import re
from pathlib import Path
import subprocess
import sys
import tempfile
import time
import unittest

ROOT = Path(__file__).resolve().parents[1]

class OptionsTests(unittest.TestCase):
    def run_options(self, content, env=None):
        with tempfile.TemporaryDirectory(dir=ROOT / 'cache/build-work', prefix='options-test-') as folder:
            cfg=Path(folder)/'options.ini';cfg.write_text(content.replace('__MARKER__', str(Path(folder)/'should-not-exist')))
            marker=Path(folder)/'should-not-exist'
            context={'PATH':os.environ['PATH'],'HOME':os.environ['HOME'],'LANG':'C.UTF-8'}
            context.update(env or {})
            command='source "$1/launcher-options.sh"; HERE="$1"; larp_read_options "$2"; larp_validate_options; larp_print_options'
            result=subprocess.run(['bash','-euo','pipefail','-c',command,'test',str(ROOT),str(cfg)],env=context,text=True,capture_output=True)
            return result, marker.exists()
    def test_console_case_paths_and_flags_preserved(self):
        r,_=self.run_options('console=Series-S\nproton="/Games/Proton - Experimental"\nRADV_PERFTEST=cswave32,sam\nVKD3D_CONFIG=dxr11,no_descriptor_heap\n')
        self.assertEqual(r.returncode,0,r.stderr)
        for expected in ['CONSOLE=series-s','PROTON=/Games/Proton - Experimental','RADV_PERFTEST=cswave32,sam','VKD3D_CONFIG=dxr11,no_descriptor_heap']:self.assertIn(expected,r.stdout)
    def test_environment_has_priority(self):
        r,_=self.run_options('console=series-s\nframe_rate=30\n',{'CONSOLE':'series-x','FRAME_RATE':'40'})
        self.assertEqual(r.returncode,0,r.stderr);self.assertIn('CONSOLE=series-x',r.stdout);self.assertIn('FRAME_RATE=40',r.stdout)
    def test_frame_rate_caps_accepted(self):
        for rate in ['30','40','60','90','120']:
            with self.subTest(rate=rate):
                r,_=self.run_options(f'frame_rate={rate}\n')
                self.assertEqual(r.returncode,0,r.stderr);self.assertIn(f'FRAME_RATE={rate}',r.stdout)
    def test_owned_durables_environment_aliases_override_ini(self):
        for env,expected in [({'OWNED_DURABLES':'none'},'none'),({'LARP_OWNED_DURABLES':'none'},'none'),({'LARP_OWNED':'none'},'none'),
                             ({'LARP_OWNED_DURABLES':'def456'},'DEF456'),({'LARP_OWNED':'def456'},'DEF456'),
                             ({'OWNED_DURABLES':'AAA1','LARP_OWNED_DURABLES':'BBB2','LARP_OWNED':'CCC3'},'AAA1'),
                             ({'LARP_OWNED_DURABLES':'BBB2','LARP_OWNED':'CCC3'},'BBB2'),
                             ({'OWNED_DURABLES':'','LARP_OWNED_DURABLES':'BBB2','LARP_OWNED':'CCC3'},'none'),
                             ({'LARP_OWNED_DURABLES':'','LARP_OWNED':'CCC3'},'none'),
                             ({'LARP_OWNED':''},'none'),({},'ABC123')]:
            with self.subTest(env=env):
                r,_=self.run_options('owned_durables = ABC123\n',env)
                self.assertEqual(r.returncode,0,r.stderr);self.assertIn(f'OWNED_DURABLES={expected}\n',r.stdout)
        for env,expected in [({'LARP_OWNED':'def456'},'DEF456,9PN4LLBR8RCH'),
                             ({'LARP_OWNED_DURABLES':'','LARP_OWNED':'def456'},'9PN4LLBR8RCH')]:
            with self.subTest(licenses_with_env=env):
                r,_=self.run_options('owned_durables = ABC123\nlicenses = ultimate\n',env)
                self.assertEqual(r.returncode,0,r.stderr);self.assertIn(f'OWNED_DURABLES={expected}\n',r.stdout)
        # Direct larp_validate_options calls (without larp_read_options) preserve presence precedence.
        for env,expected in [({'LARP_OWNED':'abc123'},'ABC123'),({'LARP_OWNED_DURABLES':'','LARP_OWNED':'abc123'},'none')]:
            with self.subTest(direct_validate=env):
                script='source "$1/launcher-options.sh"; HERE="$1"; larp_validate_options; printf "%s\n" "$OPT_OWNED_DURABLES"'
                r=subprocess.run(['bash','-euo','pipefail','-c',script,'test',str(ROOT)],env={'PATH':os.environ['PATH'],'HOME':os.environ['HOME'],**env},capture_output=True,text=True)
                self.assertEqual(r.returncode,0,r.stderr);self.assertEqual(r.stdout,f'{expected}\n')
    def test_owned_durables_alias_through_launch_linux_check_config(self):
        with tempfile.TemporaryDirectory(dir=ROOT/'cache/build-work') as folder:
            cfg=Path(folder)/'options.ini';cfg.write_text('owned_durables = ABC123\n')
            for name in ['LARP_OWNED_DURABLES','LARP_OWNED']:
                with self.subTest(name=name):
                    r=subprocess.run(['bash',str(ROOT/'launch-linux.sh'),'--options',str(cfg),'--check-config'],env={'PATH':os.environ['PATH'],'HOME':os.environ['HOME'],name:'none'},capture_output=True,text=True)
                    self.assertEqual(r.returncode,0,r.stderr);self.assertIn('OWNED_DURABLES=none\n',r.stdout)
    # Options launch-linux.sh passes to the title as LARP_<name>, with an INI value, an inherited
    # LARP_<name> value and the value expected once both are given.
    FORWARDED={'SHADER_OPT':('fast','none','none'),'MESH_EDGE_FLAGS':('1','0','0'),'SONY_PAD':('0','true','1'),
               'DUALSENSE_RUMBLE':('0','1','1'),'HAPTICS_GAIN_DB':('-6','3','3'),'HAPTICS_LOG':('0','1','1'),'PAD_TRACE':('0','1','1'),
               'PAD_EFFECTS_LOG':('0','on','1'),'DUALSENSE_ICONS':('0','auto','auto'),
               'DUALSENSE_ICONS_PATH':('/ini/icons','/env/icons','/env/icons'),'PHONE_PHOTO_BACK':('1','false','0'),
               'DSP_PASS':('4','0','0'),'DSP_PASS_GAIN':('5.0','2.5','2.5'),'DSP_PASS_MAX_IR':('65536','4096','4096'),
               'DSP_PHONE':('300,3400','0','0'),'DSP_LOG':('0','1','1'),
               'SHOW_ALL_VENDOR_FEATURES':('1','off','0')}
    def test_forwarded_options_cover_the_launcher_list(self):
        script='source "$1/launcher-options.sh"; printf "%s\\n" "${LARP_FORWARDED_OPTIONS[@]}"'
        r=subprocess.run(['bash','-euo','pipefail','-c',script,'test',str(ROOT)],env={'PATH':os.environ['PATH']},capture_output=True,text=True)
        self.assertEqual(r.returncode,0,r.stderr);self.assertEqual(sorted(r.stdout.split()),sorted(self.FORWARDED))
        # Every short name launch-linux.sh turns into LARP_<name> and options.ini accepts under that name.
        source=(ROOT/'launch-linux.sh').read_text()
        names=set(re.findall(r'^USER_([A-Z0-9_]+)="\$\{\1:-\$\{LARP_\1',source,re.M))
        names|=set(re.findall(r'\$\{([A-Z0-9_]+):-\}" \]; then export LARP_\1=',source))
        script='source "$1/launcher-options.sh"; shift; for n; do if larp_option_target "$n" 2>/dev/null && [[ $REPLY == "$n" ]]; then printf "%s\\n" "$n"; fi; done'
        r=subprocess.run(['bash','-euo','pipefail','-c',script,'test',str(ROOT),*sorted(names)],env={'PATH':os.environ['PATH']},capture_output=True,text=True)
        self.assertEqual(r.returncode,0,r.stderr);self.assertEqual(sorted(r.stdout.split()),sorted(self.FORWARDED))
    def test_larp_environment_overrides_forwarded_ini_options(self):
        for name,(ini,env,expected) in self.FORWARDED.items():
            with self.subTest(name=name):
                r,_=self.run_options(f'{name.lower()} = {ini}\n',{f'LARP_{name}':env})
                self.assertEqual(r.returncode,0,r.stderr);self.assertIn(f'\n{name}={expected}\n',r.stdout)
                r,_=self.run_options(f'{name.lower()} = {ini}\n')
                self.assertEqual(r.returncode,0,r.stderr);self.assertIn(f'\n{name}={ini}\n',r.stdout)
        for env,expected in [({'SONY_PAD':'0','LARP_SONY_PAD':'1'},'0'),({'LARP_SONY_PAD':''},''),({'SONY_PAD':''},'')]:
            with self.subTest(env=env):
                r,_=self.run_options('sony_pad = 1\n',env)
                self.assertEqual(r.returncode,0,r.stderr);self.assertIn(f'\nSONY_PAD={expected}\n',r.stdout)
        r,_=self.run_options('sony_pad = 0\n',{'LARP_SONY_PAD':'maybe'})
        self.assertNotEqual(r.returncode,0)
    def test_perf_lows_option_accepts_boolean(self):
        script = 'source "$1/launcher-options.sh"; larp_option_target LARP_PERF_LOWS; test "$REPLY" = LARP_PERF_LOWS; LARP_PERF_LOWS=false; larp_validate_options; test "$LARP_PERF_LOWS" = 0'
        result = subprocess.run(['bash', '-c', script, 'test', str(ROOT)], capture_output=True, text=True)
        self.assertEqual(result.returncode, 0, result.stderr)

    def test_larp_environment_over_ini_reaches_the_title(self):
        source=(ROOT/'launch-linux.sh').read_text()
        start=source.index('# Save supported user overrides before cleaning inherited LARP_* variables')
        end=source.index('\nTITLE_WIN=',start)
        names=['LARP_SONY_PAD','LARP_SHADER_OPT','LARP_DSP_LOG','LARP_DUALSENSE_ICONS','LARP_DUALSENSE_ICONS_PATH','LARP_FSR_PATH','LARP_DLSS_PATH','LARP_STREAMLINE_DIR','LARP_ANR_PATH']
        with tempfile.TemporaryDirectory(dir=ROOT/'cache/build-work') as folder:
            icons=Path(folder)/'icons';icons.mkdir()
            cfg=Path(folder)/'options.ini'
            cfg.write_text('sony_pad = 0\nshader_opt = fast\ndsp_log = 0\ndualsense_icons = 0\ndualsense_icons_path = /ini/icons\n'
                           'fsr_path = /ini/fsr\ndlss_path = /ini/dlss\nstreamline_dir = /ini/sl\nanr_path = /ini/anr\n')
            script=('source "$1/launcher-options.sh"; HERE="$1"; larp_read_options "$2"; larp_validate_options; '
                    'win_path() { printf "Z:%s" "$1"; }; BIN=/nonexistent; NVIDIA_ON=1; MESA_SELECT=; PROBE_MODE=0; WARM_MODE=0; WAYLAND_MODE=x11; GAME_DIR=/game; '
                    +source[start:end]+'\nfor v in '+' '.join(names)+'; do printf "%s=<%s>\\n" "$v" "${!v-unset}"; done')
            base={'PATH':os.environ['PATH'],'HOME':os.environ['HOME']}
            cases=[({'LARP_SONY_PAD':'1','LARP_SHADER_OPT':'none','LARP_DUALSENSE_ICONS':'on','LARP_DUALSENSE_ICONS_PATH':str(icons),
                     'FSR_PATH':'/env/fsr','DLSS_PATH':'rel/dlss','STREAMLINE_DIR':'/env/sl','ANR_PATH':'/env/anr'},
                    ['<1>','<none>','<0>','<1>',f'<Z:{icons}>','<Z:/env/fsr>',f'<Z:{folder}/rel/dlss>','<Z:/env/sl>','<Z:/env/anr>']),
                   ({'LARP_FSR_PATH':'/larp/fsr','LARP_DUALSENSE_ICONS':'','LARP_ANR_PATH':'/larp/anr'},
                    ['<0>','<fast>','<0>','<auto>','<unset>','<Z:/larp/fsr>','<Z:/ini/dlss>','<Z:/ini/sl>','<Z:/larp/anr>']),
                   ({},['<0>','<fast>','<0>','<0>','<unset>','<Z:/ini/fsr>','<Z:/ini/dlss>','<Z:/ini/sl>','<Z:/ini/anr>'])]
            for env,expected in cases:
                with self.subTest(env=env):
                    r=subprocess.run(['bash','-euo','pipefail','-c',script,'test',str(ROOT),str(cfg)],env={**base,**env},cwd=folder,capture_output=True,text=True)
                    self.assertEqual(r.returncode,0,r.stderr)
                    self.assertEqual(r.stdout,''.join(f'{n}={e}\n' for n,e in zip(names,expected)))
    def test_anr_asked_without_its_provider_says_where_to_get_it(self):
        source=(ROOT/'launch-linux.sh').read_text()
        start=source.index('# ANR or XeSS named as the frame generator in the environment')
        end=source.index('\nif [ -n "$USER_DSP_PASS" ]',start)
        with tempfile.TemporaryDirectory(dir=ROOT/'cache/build-work') as folder:
            bin_dir=Path(folder)/'bin'
            script='PROBE_MODE=0; WARM_MODE=0; LOG=/dev/null; BIN="$1"; USER_ANR_PATH="${2:-}"; '+source[start:end]
            base={'PATH':os.environ['PATH'],'HOME':os.environ['HOME']}
            def run(generator,anr_path=''):
                env={**base,**({'LARP_FRAME_GENERATOR':generator} if generator is not None else {})}
                return subprocess.run(['bash','-euo','pipefail','-c',script,'test',str(bin_dir),anr_path],env=env,capture_output=True,text=True)
            for generator in ('anr','ANR','3'):
                r=run(generator)
                self.assertEqual(r.returncode,0,r.stderr)
                self.assertIn('anr-fg-V.B20-addon.zip',r.stderr)
                self.assertIn(f'{bin_dir}/anr/dlssg/nvngx_dlssg.dll is missing',r.stderr)
            for generator in (None,'fsr','dlss','1'):
                r=run(generator)
                self.assertEqual((r.returncode,r.stderr),(0,''),generator)
            provider=bin_dir/'anr'/'dlssg';provider.mkdir(parents=True);(provider/'nvngx_dlssg.dll').write_bytes(b'MZ')
            self.assertEqual(run('anr').stderr,'')
            self.assertIn('/elsewhere/nvngx_dlssg.dll is missing',run('anr','/elsewhere').stderr)
            self.assertEqual(run('anr','C:\\anr').stderr,'','a Windows path is not checked from Linux')
    def test_xess_asked_without_its_runtime_says_where_to_get_it(self):
        source=(ROOT/'launch-linux.sh').read_text()
        start=source.index('# ANR or XeSS named as the frame generator in the environment')
        end=source.index('\nif [ -n "$USER_DSP_PASS" ]',start)
        with tempfile.TemporaryDirectory(dir=ROOT/'cache/build-work') as folder:
            bin_dir=Path(folder)/'bin'
            script='PROBE_MODE=0; WARM_MODE=0; LOG=/dev/null; BIN="$1"; EXE_PATH="$2"; USER_ANR_PATH=; '+source[start:end]
            base={'PATH':os.environ['PATH'],'HOME':os.environ['HOME']}
            def run(generator,exe=None):
                env={**base,**({'LARP_FRAME_GENERATOR':generator} if generator is not None else {})}
                exe=exe or str(bin_dir/'larp.exe')
                return subprocess.run(['bash','-euo','pipefail','-c',script,'test',str(bin_dir),exe],env=env,capture_output=True,text=True)
            for generator in ('xess','XeSS','4'):
                r=run(generator)
                self.assertEqual(r.returncode,0,r.stderr)
                self.assertIn('XeSS_SDK_3.0.2.zip',r.stderr)
                self.assertIn(f'{bin_dir}/xess/libxess_fg.dll is missing',r.stderr)
                self.assertEqual(r.stderr.count('warning:'),1)
            for generator in (None,'fsr','anr','5'):
                self.assertNotIn('XeSS',run(generator).stderr,generator)
            runtime=bin_dir/'xess';runtime.mkdir(parents=True);(runtime/'libxess_fg.dll').write_bytes(b'MZ')
            self.assertIn(f'{runtime}/libxell.dll is missing',run('xess').stderr)
            (runtime/'libxell.dll').write_bytes(b'MZ')
            self.assertEqual(run('xess').stderr,'')
            # The runtime is looked for beside the larp.exe that is run (LARP_EXE), not in bin/.
            other=Path(folder)/'other'/'larp-test.exe'
            self.assertIn(f'{other.parent}/xess/libxess_fg.dll is missing',run('xess',str(other)).stderr)
    def test_xess_upscaler_asked_without_its_runtime_says_where_to_get_it(self):
        source=(ROOT/'launch-linux.sh').read_text()
        start=source.index('# XeSS named as the upscaler in the environment')
        end=source.index('# ANR or XeSS named as the frame generator in the environment',start)
        with tempfile.TemporaryDirectory(dir=ROOT/'cache/build-work') as folder:
            bin_dir=Path(folder)/'bin'
            script='PROBE_MODE=0; WARM_MODE=0; LOG=/dev/null; EXE_PATH="$1"; USER_UPSCALER="${2:-}"; '+source[start:end]
            base={'PATH':os.environ['PATH'],'HOME':os.environ['HOME']}
            def run(upscaler,exe=None):
                exe=exe or str(bin_dir/'larp.exe')
                return subprocess.run(['bash','-euo','pipefail','-c',script,'test',exe,upscaler],env=base,capture_output=True,text=True)
            for upscaler in ('xess','XeSS','3'):
                r=run(upscaler)
                self.assertEqual(r.returncode,0,r.stderr)
                self.assertIn('XeSS_SDK_3.0.2.zip',r.stderr)
                self.assertIn(f'{bin_dir}/xess/libxess.dll is missing',r.stderr)
                self.assertIn('fallback order is FSR, DLSS, then the native renderer',r.stderr)
            for upscaler in ('','fsr','dlss','off','4'):
                self.assertEqual(run(upscaler).stderr,'',upscaler)
            runtime=bin_dir/'xess';runtime.mkdir(parents=True);(runtime/'libxess.dll').write_bytes(b'MZ')
            self.assertEqual(run('xess').stderr,'')
            # Looked for beside the larp.exe that is run (LARP_EXE), not in bin/.
            other=Path(folder)/'other'/'larp-test.exe'
            self.assertIn(f'{other.parent}/xess/libxess.dll is missing',run('xess',str(other)).stderr)
    def test_forwarded_ini_keys_do_not_depend_on_ifs(self):
        with tempfile.TemporaryDirectory(dir=ROOT/'cache/build-work') as folder:
            cfg=Path(folder)/'options.ini';cfg.write_text('sony_pad = 1\ndualsense_icons_path = /icons\n')
            for ifs in (',',''):
                with self.subTest(ifs=ifs):
                    script='source "$1/launcher-options.sh"; HERE="$1"; IFS="$3"; larp_read_options "$2"; printf "%s|%s" "$SONY_PAD" "$DUALSENSE_ICONS_PATH"'
                    r=subprocess.run(['bash','-euo','pipefail','-c',script,'test',str(ROOT),str(cfg),ifs],env={'PATH':os.environ['PATH']},capture_output=True,text=True)
                    self.assertEqual(r.returncode,0,r.stderr);self.assertEqual(r.stdout,'1|/icons')
    def test_invalid_values_are_rejected(self):
        for text in ['console=ps5','frame_rate=45','frame_rate=144','gamemode=perhaps','unknown_option=1','[unexpected]\nconsole=series-x','stream_budget=-1','FSR4_MODEL=bad','FSR4_FG_FP8_EMULATION=maybe']:
            with self.subTest(text=text):
                r,_=self.run_options(text+'\n');self.assertNotEqual(r.returncode,0)
    def test_sections_comments_quotes_and_equals(self):
        r,_=self.run_options('[launcher]\nconsole=series-x ; note\n[mesa]\nRADV_DEBUG="A;B#C" # note\n[environment]\nMANGOHUD_CONFIG=toggle_hud=Shift_R+F12\n')
        self.assertEqual(r.returncode,0,r.stderr);self.assertIn('RADV_DEBUG=A;B#C',r.stdout);self.assertIn('MANGOHUD_CONFIG=toggle_hud=Shift_R+F12',r.stdout)
    def test_duplicate_keys_and_unmatched_quotes_are_rejected(self):
        for text in ['console=series-x\nCONSOLE=series-s\n','proton="unterminated\n']:
            r,_=self.run_options(text);self.assertNotEqual(r.returncode,0)
    def test_values_are_not_executed(self):
        r,exists=self.run_options('RADV_DEBUG=$(touch __MARKER__)\n')
        self.assertEqual(r.returncode,0,r.stderr);self.assertIn('RADV_DEBUG=$(touch ',r.stdout);self.assertFalse(exists)
    def test_boolean_names_and_model_alias(self):
        r,_=self.run_options('gamemode=yes\nmangohud=off\nfsr4_model=INT8_LITE\nmlfg_upgrade=true\n')
        self.assertEqual(r.returncode,0,r.stderr)
        for expected in ['GAMEMODE=1','MANGOHUD=0','FSR4_MODEL=int8_lite','MLFG_UPGRADE=1']:self.assertIn(expected,r.stdout)
    def test_vram_log_option_is_a_boolean_for_the_title(self):
        for text,value in [('vram_log=on\n','1'),('VRAM_LOG=no\n','0'),('larp_vram_log=1\n','1')]:
            with self.subTest(text=text):
                r,_=self.run_options(text);self.assertEqual(r.returncode,0,r.stderr);self.assertIn(f'LARP_VRAM_LOG={value}',r.stdout)
        r,_=self.run_options('vram_log=sometimes\n');self.assertNotEqual(r.returncode,0)
        r,_=self.run_options('vram_log=0\n',env={'LARP_VRAM_LOG':'1'});self.assertEqual(r.returncode,0,r.stderr);self.assertIn('LARP_VRAM_LOG=1',r.stdout)
        script='larp_option_is_default LARP_VRAM_LOG 0 && echo default; larp_option_is_default LARP_VRAM_LOG 1 || echo custom'
        self.assertEqual(self.bash(script),'default\ncustom\n')
    def test_no_frame_cap_is_forced_when_omitted(self):
        r,_=self.run_options('console=series-x\n');self.assertEqual(r.returncode,0,r.stderr);self.assertIn('FRAME_RATE=(game settings)',r.stdout)

    def test_empty_configuration_and_first_comment(self):
        r,_=self.run_options('');self.assertEqual(r.returncode,0,r.stderr)
        r,_=self.run_options('RADV_DEBUG=one # first ; later\n');self.assertEqual(r.returncode,0,r.stderr);self.assertIn('RADV_DEBUG=one\n',r.stdout)
    def test_disallowed_environment_namespace(self):
        r,_=self.run_options('LD_PRELOAD=/unknown.so\n');self.assertNotEqual(r.returncode,0)
    def test_cli_overrides_ini_before_any_wine_start(self):
        with tempfile.TemporaryDirectory(dir=ROOT/'cache/build-work') as folder:
            cfg=Path(folder)/'options.ini';cfg.write_text('game_dir=/ini\nconsole=series-s\n')
            r=subprocess.run(['bash',str(ROOT/'launch-linux.sh'),'--options',str(cfg),'--game-dir','/cli','--check-config'],env={'PATH':os.environ['PATH'],'HOME':os.environ['HOME']},capture_output=True,text=True)
            self.assertEqual(r.returncode,0,r.stderr);self.assertIn('GAME_DIR=/cli',r.stdout);self.assertIn('CONSOLE=series-s',r.stdout)

    def test_vkd3d_and_fsr_sections(self):
        r,_=self.run_options('[vkd3d]\nVKD3D_FORCE_WAVE32=1\n[fsr]\nFSR4_MODEL=int8_lite\n')
        self.assertEqual(r.returncode,0,r.stderr);self.assertIn('VKD3D_FORCE_WAVE32=1',r.stdout)

    def test_dualsense_icons_has_three_states(self):
        for given, shown in [('auto','auto'),('Auto','auto'),('1','1'),('off','0')]:
            with self.subTest(given=given):
                r,_=self.run_options(f'dualsense_icons={given}\n');self.assertEqual(r.returncode,0,r.stderr);self.assertIn(f'DUALSENSE_ICONS={shown}\n',r.stdout)
                r,_=self.run_options('dualsense_icons=0\n',{'DUALSENSE_ICONS':given});self.assertEqual(r.returncode,0,r.stderr);self.assertIn(f'DUALSENSE_ICONS={shown}\n',r.stdout)
        r,_=self.run_options('dualsense_icons=sometimes\n');self.assertNotEqual(r.returncode,0);self.assertIn('auto, 0 or 1',r.stderr)

    def test_paths_are_checked_without_reading_options(self):
        script='source "$1/launcher-options.sh"; HERE="$1"; GAME_DIR=rel/game; larp_validate_options; printf "%s\n" "$GAME_DIR"'
        with tempfile.TemporaryDirectory(dir=ROOT/'cache/build-work') as folder:
            r=subprocess.run(['bash','-euo','pipefail','-c',script,'test',str(ROOT)],env={'PATH':os.environ['PATH'],'HOME':os.environ['HOME']},cwd=folder,capture_output=True,text=True)
            self.assertEqual(r.returncode,0,r.stderr);self.assertEqual(r.stdout,f'{folder}/rel/game\n')
    def test_relative_paths_follow_their_source(self):
        # From options.ini: relative to the launcher's folder. From the command line or the
        # environment: relative to the folder the launcher was started in.
        clean={'PATH':os.environ['PATH'],'HOME':os.environ['HOME']}
        with tempfile.TemporaryDirectory(dir=ROOT/'cache/build-work') as folder:
            cfg=Path(folder)/'options.ini';cfg.write_text('game_dir=ini-game\nlarp_exe=bin/other.exe\nvkd3d_dir=ini-vkd3d\n')
            launch=['bash',str(ROOT/'launch-linux.sh'),'--options',str(cfg),'--check-config']
            r=subprocess.run(launch,env=clean,cwd=folder,capture_output=True,text=True)
            self.assertEqual(r.returncode,0,r.stderr)
            for expected in [f'GAME_DIR={ROOT}/ini-game\n',f'LARP_EXE={ROOT}/bin/other.exe\n',f'VKD3D_DIR={ROOT}/ini-vkd3d\n']:self.assertIn(expected,r.stdout)
            r=subprocess.run(launch+['--game-dir','./cli-game'],env=clean,cwd=folder,capture_output=True,text=True)
            self.assertEqual(r.returncode,0,r.stderr);self.assertIn(f'GAME_DIR={folder}/./cli-game\n',r.stdout)
            r=subprocess.run(launch,env={**clean,'GAME_DIR':'env-game','LARP_EXE':'env.exe','VKD3D_DIR':'env-vkd3d'},cwd=folder,capture_output=True,text=True)
            self.assertEqual(r.returncode,0,r.stderr)
            for expected in [f'GAME_DIR={folder}/env-game\n',f'LARP_EXE={folder}/env.exe\n',f'VKD3D_DIR={folder}/env-vkd3d\n']:self.assertIn(expected,r.stdout)
            r=subprocess.run(launch,env={**clean,'GAME_DIR':'/abs/game','PROTON':'~/proton'},cwd=folder,capture_output=True,text=True)
            self.assertEqual(r.returncode,0,r.stderr);self.assertIn('GAME_DIR=/abs/game\n',r.stdout);self.assertIn(f'PROTON={os.environ["HOME"]}/proton\n',r.stdout)

    def test_fsr4_fg_is_read_from_options_ini(self):
        clean={'PATH':os.environ['PATH'],'HOME':os.environ['HOME']}
        with tempfile.TemporaryDirectory(dir=ROOT/'cache/build-work') as folder:
            for text, env, args, shown in [('fsr4_fg=1\n',{},[],'1'),('fsr4_fg=TRUE\n',{},[],'1'),('fsr4_fg=1\n',{'FSR4_FG':'0'},[],'0'),('fsr4_fg=0\n',{},['--fsr4-fg'],'1')]:
                with self.subTest(text=text,env=env,args=args):
                    cfg=Path(folder)/'options.ini';cfg.write_text(text)
                    r=subprocess.run(['bash',str(ROOT/'launch-linux.sh'),'--options',str(cfg),'--check-config']+args,env={**clean,**env},capture_output=True,text=True)
                    self.assertEqual(r.returncode,0,r.stderr);self.assertIn(f'FSR4_FG={shown}\n',r.stdout)
        r,_=self.run_options('fsr4_fg=maybe\n');self.assertNotEqual(r.returncode,0)

    def test_explicit_missing_options_is_an_error(self):
        r=subprocess.run(['bash',str(ROOT/'launch-linux.sh'),'--options','/nonexistent-larp-test/options.ini','--check-config'],env={'PATH':os.environ['PATH'],'HOME':os.environ['HOME']},capture_output=True,text=True)
        self.assertNotEqual(r.returncode,0)

    def test_runtime_wrappers_preserve_arguments(self):
        with tempfile.TemporaryDirectory(dir=ROOT/'cache/build-work') as folder:
            for name in ['gamemoderun','mangohud']:
                p=Path(folder)/name;p.write_text('#!/bin/bash\nprintf "%s\\n" '+name+'\nexec "$@"\n');p.chmod(0o755)
            script='source "$1/launcher-options.sh"; GAMEMODE=1; MANGOHUD=1; larp_runtime_wrappers; "${RUNTIME_WRAPPERS[@]}" /usr/bin/printf "ARG:<%s>\\n" "with spaces"'
            r=subprocess.run(['/bin/bash','-euo','pipefail','-c',script,'test',str(ROOT)],env={'PATH':folder,'HOME':os.environ['HOME']},capture_output=True,text=True)
            self.assertEqual(r.returncode,0,r.stderr);self.assertEqual(r.stdout,'gamemoderun\nmangohud\nARG:<with spaces>\n')
    def test_gamescope_options_are_validated(self):
        r,_=self.run_options('gamescope=on\ngamescope_resolution=2560X1440\ngamescope_refresh=165\ngamescope_vrr=off\ngamescope_args=--force-grab-cursor -F fsr\n')
        self.assertEqual(r.returncode,0,r.stderr)
        for expected in ['GAMESCOPE=1','GAMESCOPE_RESOLUTION=2560x1440','GAMESCOPE_REFRESH=165','GAMESCOPE_VRR=0','GAMESCOPE_ARGS=--force-grab-cursor -F fsr']:self.assertIn(expected,r.stdout)
        for text in ['gamescope=maybe','gamescope_resolution=wide','gamescope_output=3440','gamescope_refresh=60.5','gamescope_vrr=sometimes']:
            with self.subTest(text=text):
                r,_=self.run_options(text+'\n');self.assertNotEqual(r.returncode,0)
    def test_gamescope_command_fits_game_into_monitor(self):
        with tempfile.TemporaryDirectory(dir=ROOT/'cache/build-work') as folder:
            fake=Path(folder)
            (fake/'gamescope').write_text('#!/bin/sh\n');(fake/'gamescope').chmod(0o755)
            (fake/'xrandr').write_text('#!/bin/sh\ncat <<EOF\nDP-2 connected 2560x1440+0+0 (normal) 597mm x 336mm\n   2560x1440    164.90*+\nDP-1 connected primary 3440x1440+2560+0 (normal) 800mm x 337mm\n   3440x1440    164.87*+  59.97\nEOF\n');(fake/'xrandr').chmod(0o755)
            env={'PATH':f'{fake}:/usr/bin:/bin'}
            def command(extra=''):
                script='source "$1/launcher-options.sh"; GAMESCOPE=1; '+extra+' larp_gamescope_command; printf "%s|" "${GAMESCOPE_CMD[@]}"; printf "%s" "$GAMESCOPE_GAME_SIZE"'
                r=subprocess.run(['bash','-euo','pipefail','-c',script,'test',str(ROOT)],env=env,capture_output=True,text=True)
                self.assertEqual(r.returncode,0,r.stderr);return r.stdout
            self.assertEqual(command(),'gamescope|-w|2560|-h|1440|-W|3440|-H|1440|-r|165|-S|fit|-f|--adaptive-sync|--|2560x1440')
            self.assertEqual(command('RESOLUTION=1920x1080; GAMESCOPE_ARGS="--force-grab-cursor  -F fsr";'),'gamescope|-w|1920|-h|1080|-W|3440|-H|1440|-r|165|-S|fit|-f|--adaptive-sync|--force-grab-cursor|-F|fsr|--|1920x1080')
            self.assertEqual(command('GAMESCOPE_RESOLUTION=1280x720; GAMESCOPE_OUTPUT=2560x1440; GAMESCOPE_REFRESH=120;'),'gamescope|-w|1280|-h|720|-W|2560|-H|1440|-r|120|-S|fit|-f|--adaptive-sync|--|1280x720')
            self.assertEqual(command('GAMESCOPE_VRR=0;'),'gamescope|-w|2560|-h|1440|-W|3440|-H|1440|-r|165|-S|fit|-f|--|2560x1440')
            r=subprocess.run(['/bin/bash','-c','source "$1/launcher-options.sh"; GAMESCOPE=1; larp_gamescope_command','test',str(ROOT)],env={'PATH':str(fake/'empty')},capture_output=True,text=True)
            self.assertNotEqual(r.returncode,0)
    def launcher(self, args, content, env=None):
        with tempfile.TemporaryDirectory(dir=ROOT / 'cache/build-work', prefix='options-test-') as folder:
            cfg=Path(folder)/'options.ini';cfg.write_text(content)
            context={'PATH':os.environ['PATH'],'HOME':os.environ['HOME'],'LANG':'C.UTF-8'}
            context.update(env or {})
            return subprocess.run(['bash',str(ROOT/'launch-linux.sh'),'--options',str(cfg),*args,'--check-config'],env=context,text=True,capture_output=True)
    def test_safe_mode_keeps_paths_and_licences_and_leaves_out_the_rest(self):
        content='game_dir=/games/title\nconsole=series-s\nmangohud=1\ngamescope=1\nintro=0\nlicenses=ultimate\nnot_an_option=1\nframe_rate=fast\na stray line\nbad key=1\n[no such section]\n[nosuchsection]\n[mesa]\nRADV_DEBUG=nocompute\n'
        env={'RESOLUTION':'1280x720','LARP_UPSCALER':'fsr','PROTON':'/opt/proton','GAMESCOPE_OUTPUT':'bad'}
        r=self.launcher(['--safe','--fsr4-fg'],content,env)
        self.assertEqual(r.returncode,0,r.stderr)
        lines=r.stdout.splitlines()
        for expected in ['GAME_DIR=/games/title','PROTON=/opt/proton','CONSOLE=series-x','MANGOHUD=0','GAMESCOPE=0','LICENSES=ultimate','SAFE_MODE=1']:self.assertIn(expected,lines)
        self.assertEqual([l.split('=',1)[1] for l in lines if l.startswith('SAFE_MODE_NOT_USED=')],
                         ['console=series-s','mangohud=1','gamescope=1','frame_rate=fast','radv_debug=nocompute','GAMESCOPE_OUTPUT=bad','LARP_UPSCALER=fsr','RESOLUTION=1280x720','--fsr4-fg'])
        self.assertNotIn('RADV_DEBUG=nocompute',lines)
        # Without --safe the same file and environment are an error, and say so.
        r=self.launcher([],content,env);self.assertNotEqual(r.returncode,0);self.assertNotIn('SAFE_MODE=1',r.stdout)
        r=self.launcher([],'mangohud=0\n');self.assertEqual(r.returncode,0,r.stderr);self.assertNotIn('SAFE_MODE',r.stdout)
    def bash(self, script, env=None, args=()):
        context={'PATH':os.environ['PATH'],'HOME':os.environ['HOME'],'LANG':'C.UTF-8'};context.update(env or {})
        r=subprocess.run(['bash','-euo','pipefail','-c','source "$1/launcher-options.sh"; HERE="$1"; shift; '+script,'test',str(ROOT),*args],env=context,text=True,capture_output=True)
        self.assertEqual(r.returncode,0,r.stderr);return r.stdout
    def test_custom_options_list_what_is_beyond_the_defaults_in_order(self):
        with tempfile.TemporaryDirectory(dir=ROOT / 'cache/build-work', prefix='options-test-') as folder:
            cfg=Path(folder)/'options.ini';cfg.write_text('proton=/opt/proton\nconsole=series-x\nmangohud=on\ngamemode=0\n[vkd3d]\nVKD3D_CONFIG=dxr11,no_descriptor_heap\nvkd3d_dir=vkd3d-proton\n[mesa]\nRADV_PERFTEST=sam\n')
            script='larp_capture_launch; LARP_CLI_OPTIONS=(--gamescope); larp_read_options "$1"; larp_validate_options; larp_custom_options; printf "%s\n" "${LARP_CUSTOM_OPTIONS[@]}"; larp_custom_options_line; printf "%s" "$REPLY"'
            out=self.bash(script,{'WAYLAND':'1','HDR':'on\twith tab','GAME_DIR':'/games/title','TERM':'xterm','GAMEMODE':'1','VKD3D_FORCE_WAVE32':'0'},[str(cfg)])
        self.assertEqual(out.splitlines()[:-1],['mangohud=1','vkd3d_config=dxr11,no_descriptor_heap','radv_perftest=sam','GAMEMODE=1','HDR=on\twith tab','WAYLAND=1','--gamescope'])
        self.assertEqual(out.splitlines()[-1],'mangohud=1\tvkd3d_config=dxr11,no_descriptor_heap\tradv_perftest=sam\tGAMEMODE=1\tHDR=on with tab\tWAYLAND=1\t--gamescope')
        self.assertEqual(self.bash('larp_capture_launch; LARP_CLI_OPTIONS=(); larp_read_options /nonexistent; larp_validate_options; larp_custom_options; echo "${#LARP_CUSTOM_OPTIONS[@]}"'),'0\n')
    def test_every_short_option_name_is_one_safe_mode_clears(self):
        import re
        source=(ROOT/'launch-linux.sh').read_text()
        names=set(re.findall(r'^USER_[A-Z0-9_]+="\$\{([A-Z0-9_]+):-',source,re.M))|set(re.findall(r'^  ([A-Z][A-Z0-9_]+)=\S+ +\S',source[source.index('Optional environment variables:'):source.index('EOF\n}')],re.M))
        self.assertGreater(len(names),60)
        kept={'PROTON','LICENSES','OWNED_DURABLES','LARP_EXE','LARP_SRC','D3DCOMPILER_47'}
        script='for name in "$@"; do if ! larp_is_option_variable "$name" && ! larp_safe_mode_keeps "$name"; then echo "$name"; fi; done; for name in PATH HOME DISPLAY WAYLAND_DISPLAY XDG_RUNTIME_DIR LD_PRELOAD WINEPREFIX STEAM_COMPAT_DATA_PATH; do if larp_is_option_variable "$name"; then echo "cleared $name"; fi; done; for name in PROTON LICENSES OWNED_DURABLES LARP_EXE LARP_SRC D3DCOMPILER_47 GAME_DIR; do if larp_is_option_variable "$name"; then echo "not kept $name"; fi; done'
        self.assertEqual(self.bash(script,args=sorted(names)),'')
        self.assertTrue(kept<=names)
    def test_a_restart_starts_the_launcher_as_it_was_started(self):
        script=('larp_capture_launch "$@"; export CHANGED=after ADDED=1 LARP_RESOLUTION=1x1; unset REMOVED; cd /; '
                'larp_restart_args "$MODE" "${LARP_START_ARGS[@]}"; cd "$LARP_START_PWD"; '
                'exec env -i "${LARP_START_ENV[@]}" bash -c \'printf "%s|" "$CHANGED" "${ADDED-unset}" "$REMOVED" "$MULTI" "${LARP_RESOLUTION-unset}" "$PWD" "$@"\' restart "${LARP_RESTART_ARGS[@]}"')
        env={'CHANGED':'before','REMOVED':'still here','MULTI':'two\nlines = kept','PWD':os.getcwd()}
        args=['--rebuild','--game-dir','/games/a title','--safe','--options','--safe','--gamescope']
        out=self.bash(script,{**env,'MODE':'restart'},args)
        self.assertEqual(out,'before|unset|still here|two\nlines = kept|unset|'+os.getcwd()+'|--game-dir|/games/a title|--options|--safe|--gamescope|')
        out=self.bash(script,{**env,'MODE':'safe'},args)
        self.assertTrue(out.endswith('|--safe|--game-dir|/games/a title|--options|--safe|--gamescope|'),out)
    def test_restart_request_is_one_of_two_words(self):
        with tempfile.TemporaryDirectory(dir=ROOT / 'cache/build-work', prefix='options-test-') as folder:
            for text,expected in [('restart\n','restart'),('safe\r\n','safe'),('safe','safe'),('',''),('rm -rf /\n',''),(None,'')]:
                with self.subTest(text=text):
                    path=Path(folder)/'request'
                    if text is None: path.unlink()
                    else: path.write_text(text)
                    self.assertEqual(self.bash('larp_restart_request "$1"; printf "%s" "$REPLY"',args=[str(path)]),expected)
    def test_missing_runtime_wrapper_fails(self):
        script='source "$1/launcher-options.sh"; GAMEMODE=1; MANGOHUD=0; larp_runtime_wrappers'
        r=subprocess.run(['/bin/bash','-euo','pipefail','-c',script,'test',str(ROOT)],env={'PATH':'/nonexistent','HOME':os.environ['HOME']},capture_output=True,text=True)
        self.assertNotEqual(r.returncode,0);self.assertIn('requires gamemoderun',r.stderr)
    def test_transfer_stats_survives_launcher_environment_cleanup(self):
        source = (ROOT / 'launch-linux.sh').read_text()
        start = source.index('# Save supported user overrides before cleaning inherited LARP_* variables')
        end = source.index('if [ -n "$USER_DLSS_PATH" ]', start)
        cleanup = source[start:end]
        script = 'win_path() { printf "%s" "$1"; }; HERE=/example; ' + cleanup + '\nprintf "TRANSFER=<%s> OTHER=<%s>\n" "${LARP_TRANSFER_STATS-unset}" "${LARP_OTHER-unset}"'
        for value in ('1', '0', None):
            with self.subTest(value=value):
                env = {'PATH': os.environ['PATH'], 'LARP_OTHER': 'kept'}
                if value is not None:
                    env['LARP_TRANSFER_STATS'] = value
                result = subprocess.run(['bash', '-euo', 'pipefail', '-c', script], env=env, text=True, capture_output=True)
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertEqual(result.stdout.strip(), f'TRANSFER=<{value if value is not None else "unset"}> OTHER=<kept>')

    def test_streamline_dir_survives_launcher_environment_cleanup(self):
        source = (ROOT / 'launch-linux.sh').read_text()
        start = source.index('# Save supported user overrides before cleaning inherited LARP_* variables')
        end = source.index('if [ -n "$USER_SDL_PATH" ]', start)
        script = 'win_path() { printf "Z:%s" "$1"; }; HERE=/example; BIN=/example/bin; ' + source[start:end] + '\nprintf "<%s>\n" "${LARP_STREAMLINE_DIR-unset}"'
        for value, shown in (('/opt/streamline', 'Z:/opt/streamline'), (None, 'unset')):
            with self.subTest(value=value):
                env = {'PATH': os.environ['PATH']}
                if value is not None:
                    env['LARP_STREAMLINE_DIR'] = value
                result = subprocess.run(['bash', '-euo', 'pipefail', '-c', script], env=env, text=True, capture_output=True)
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertEqual(result.stdout.strip(), f'<{shown}>')
    def test_unknown_larp_overrides_pass_through_and_launcher_values_win(self):
        source = (ROOT / 'launch-linux.sh').read_text()
        start = source.index('# Save supported user overrides before cleaning inherited LARP_* variables')
        end = source.index('if [ -n "$USER_SONY_PAD" ]', start)
        check_child = (
            "bash -c 'for v in LARP_LOG LARP_D3D12_DEBUG LARP_CACHE_DIR LARP_FRAME_RATE "
            "LARP_OWNED_DURABLES LARP_DLSS_PATH LARP_FSR_PATH LARP_RESOLUTION LARP_RELAUNCHED_FROM LARP_RELAUNCH_ARGS_FILE LARP_RELAUNCH_CWD; "
            "do printf \"%s=<%s>\\n\" \"$v\" \"${!v-unset}\"; done'"
        )
        script = ('win_path() { printf "Z:%s" "$1"; }; HERE=/example; BIN=/nonexistent; OPT_FRAME_RATE=; OPT_OWNED_DURABLES=none; '
                  + source[start:end]
                  + '\n' + check_child)
        env = {'PATH': os.environ['PATH'], 'LARP_LOG': 'debug', 'LARP_D3D12_DEBUG': '1', 'LARP_CACHE_DIR': 'C:\\stale',
               'LARP_FRAME_RATE': '30', 'LARP_OWNED_DURABLES': 'STALE1', 'LARP_DLSS_PATH': '/opt/dlss',
               'LARP_FSR_PATH': '', 'LARP_RELAUNCHED_FROM': '1234', 'LARP_RELAUNCH_ARGS_FILE': 'Z:/stale/relaunch',
               'LARP_RELAUNCH_CWD': 'Z:/stale/cwd', 'RESOLUTION': '2560x1440', 'LARP_RESOLUTION': '1280x720'}
        result = subprocess.run(['bash', '-euo', 'pipefail', '-c', script], env=env, text=True, capture_output=True)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout, 'LARP_LOG=<debug>\nLARP_D3D12_DEBUG=<1>\nLARP_CACHE_DIR=<Z:/example/cache>\n'
                         'LARP_FRAME_RATE=<unset>\nLARP_OWNED_DURABLES=<none>\nLARP_DLSS_PATH=<Z:/opt/dlss>\n'
                         'LARP_FSR_PATH=<unset>\nLARP_RESOLUTION=<2560x1440>\nLARP_RELAUNCHED_FROM=<unset>\n'
                         'LARP_RELAUNCH_ARGS_FILE=<unset>\nLARP_RELAUNCH_CWD=<unset>\n')

    def test_streamline_dir_option(self):
        r,_=self.run_options('streamline_dir=bin/sl\n');self.assertEqual(r.returncode,0,r.stderr);self.assertIn(f'LARP_STREAMLINE_DIR={ROOT}/bin/sl\n',r.stdout)

    def test_strix_halo_uma_chooses_its_dll_folder(self):
        for text, env, shown in [('VKD3D_STRIX_HALO_UMA=1\n',{},f'{ROOT}/vkd3d-proton-strix-halo'),('VKD3D_STRIX_HALO_UMA=true\n',{},f'{ROOT}/vkd3d-proton-strix-halo'),
                                 ('VKD3D_STRIX_HALO_UMA=0\n',{},f'{ROOT}/vkd3d-proton'),('VKD3D_STRIX_HALO_UMA=1\n',{'VKD3D_STRIX_HALO_UMA':'0'},f'{ROOT}/vkd3d-proton'),('VKD3D_STRIX_HALO_UMA=1\nvkd3d_dir=./vkd3d-proton\n',{},f'{ROOT}/vkd3d-proton-strix-halo'),('',{},f'{ROOT}/vkd3d-proton'),('',{'VKD3D_STRIX_HALO_UMA':'1'},f'{ROOT}/vkd3d-proton-strix-halo'),
                                 ('VKD3D_STRIX_HALO_UMA=1\nvkd3d_dir=/own/build\n',{},'/own/build'),('VKD3D_STRIX_HALO_UMA=1\nvkd3d_dir=vkd3d-proton\n',{},f'{ROOT}/vkd3d-proton-strix-halo'),('VKD3D_STRIX_HALO_UMA=1\nvkd3d_dir=vkd3d-proton/\n',{},f'{ROOT}/vkd3d-proton-strix-halo'),('VKD3D_STRIX_HALO_UMA=1\n',{'VKD3D_DIR':f'{ROOT}/./vkd3d-proton//'},f'{ROOT}/vkd3d-proton-strix-halo'),('VKD3D_STRIX_HALO_UMA=0\nvkd3d_dir=vkd3d-proton/\n',{},f'{ROOT}/vkd3d-proton/'),('VKD3D_STRIX_HALO_UMA=1\n',{'VKD3D_DIR':'proton'},'proton')]:
            with self.subTest(text=text,env=env):
                r,_=self.run_options(text,env);self.assertEqual(r.returncode,0,r.stderr);self.assertIn(f'VKD3D_DIR={shown}\n',r.stdout)
        r,_=self.run_options('VKD3D_STRIX_HALO_UMA=maybe\n');self.assertNotEqual(r.returncode,0)
        with tempfile.TemporaryDirectory(dir=ROOT / 'cache/build-work', prefix='options-test-') as folder:
            cfg=Path(folder)/'options.ini';cfg.write_text('VKD3D_STRIX_HALO_UMA=true\n')
            command='source "$1/launcher-options.sh"; HERE="$1"; larp_read_options "$2"; larp_validate_options; bash -c \'printf %s "${VKD3D_STRIX_HALO_UMA-unset}"\''
            r=subprocess.run(['bash','-euo','pipefail','-c',command,'test',str(ROOT),str(cfg)],env={'PATH':os.environ['PATH'],'HOME':os.environ['HOME']},text=True,capture_output=True)
            self.assertEqual((r.returncode,r.stdout),(0,'1'),r.stderr)
    def test_strix_halo_graphics_are_told_by_device_id(self):
        source = (ROOT / 'launch-linux.sh').read_text()
        functions = source[source.index('is_strix_halo_device() {'):source.index('proton_has_wine() {')]
        script = functions + '\nfor s in 1002:1586 1002:1586! 1002:73bf 10de:1586; do if has_strix_halo_gpu "$s"; then printf "%s yes\\n" "$s"; else printf "%s no\\n" "$s"; fi; done'
        r = subprocess.run(['bash', '-euo', 'pipefail', '-c', script], env={'PATH': os.environ['PATH']}, text=True, capture_output=True)
        self.assertEqual(r.returncode, 0, r.stderr); self.assertEqual(r.stdout, '1002:1586 yes\n1002:1586! yes\n1002:73bf no\n10de:1586 no\n')

    def test_disabled_wrappers_need_no_helpers(self):
        script='source "$1/launcher-options.sh"; GAMEMODE=0; MANGOHUD=0; larp_runtime_wrappers; printf "%s" "${#RUNTIME_WRAPPERS[@]}"'
        r=subprocess.run(['/bin/bash','-euo','pipefail','-c',script,'test',str(ROOT)],env={'PATH':'/nonexistent','HOME':os.environ['HOME']},capture_output=True,text=True)
        self.assertEqual(r.returncode,0,r.stderr);self.assertEqual(r.stdout,'0')

    def _run_under_fake_reaper(self, reaper_name, cmd, env=None, mask_status=True):
        """Run `cmd` as direct child of a Linux subreaper named `reaper_name`."""
        driver = """
import ctypes, os, subprocess, sys
PR_SET_NAME = 15
PR_SET_CHILD_SUBREAPER = 36
libc = ctypes.CDLL(None, use_errno=True)
name = sys.argv[1].encode('utf-8')[:15] + b'\\x00'
if libc.prctl(PR_SET_NAME, ctypes.c_char_p(name), 0, 0, 0) != 0:
    raise OSError(ctypes.get_errno(), 'PR_SET_NAME failed')
if libc.prctl(PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0) != 0:
    raise OSError(ctypes.get_errno(), 'PR_SET_CHILD_SUBREAPER failed')
mask = sys.argv[2] == '1'
p = subprocess.Popen(sys.argv[3:])
rc = p.wait()
# Reap any adopted orphans that have already exited without blocking forever.
while True:
    try:
        pid, _ = os.waitpid(-1, os.WNOHANG)
        if pid == 0:
            break
    except ChildProcessError:
        break
sys.exit(0 if mask else rc)
"""
        run_env = {'PATH': os.environ['PATH'], 'HOME': os.environ['HOME'], 'LANG': 'C.UTF-8'}
        run_env.update(env or {})
        return subprocess.run(
            [sys.executable, '-c', driver, reaper_name, '1' if mask_status else '0', *cmd],
            env=run_env, text=True, capture_output=True, timeout=15,
        )

    def test_gamescope_session_relaunch_runs_past_grace_and_records_exit_37(self):
        with tempfile.TemporaryDirectory(dir=ROOT / 'cache/build-work', prefix='gs-relaunch-') as folder:
            d = Path(folder)
            status_file = d / 'exit-status'
            relaunch_file = d / 'relaunch-args'
            argv_log = d / 'invocations.log'
            fake_wine = d / 'fake-wine.py'
            fake_wine.write_text(f"""#!{sys.executable}
import os, sys, time
from pathlib import Path
log = Path({str(argv_log)!r})
count = len(log.read_text().splitlines()) if log.exists() else 0
with log.open('a') as f:
    f.write(repr((sys.argv[1:], os.environ.get('LARP_RELAUNCH_ARGS_FILE'), os.environ.get('LARP_RELAUNCH_CWD'))) + '\\n')
relaunch = os.environ.get('LARP_RELAUNCH_ARGS_FILE')
if count == 0:
    # Atomically publish a NUL-delimited replacement cwd + argv with spaces and `--`.
    tmp = Path(relaunch + '.tmp')
    tmp.write_bytes(b'Z:\\\\game dir\\\\sub\\x00run\\x00alt.exe\\x00--execute\\x00--\\x00-flag\\x00two words\\x00')
    tmp.rename(relaunch)
    sys.exit(0)
# Replacement run: stay alive well past the 200 ms grace period, leave a stale
# relaunch file before failing with 37 (non-zero exit must NOT relaunch again).
time.sleep(0.45)
Path(relaunch).write_bytes(b'\\x00run\\x00should-not-run\\x00')
sys.exit(37)
""")
            fake_wine.chmod(0o755)
            cmd = [
                'bash', str(ROOT / 'gamescope-session.sh'),
                '--status-file', str(status_file),
                '--relaunch-file', str(relaunch_file),
                '--relaunch-win-file', str(relaunch_file),
                '--prefix-count', '2',
                '--',
                str(fake_wine), 'larp.exe', 'run', 'initial.exe', '--', '-skipToIIS',
            ]
            r = self._run_under_fake_reaper(
                'gamescopereaper', cmd,
                env={'GAMESCOPE_SESSION_GRACE_MS': '200', 'GAMESCOPE_SESSION_KILL_MS': '200'},
                mask_status=True,
            )
            # Fake reaper masked exit 37 as 0, while status_file holds 37.
            self.assertEqual(r.returncode, 0, r.stderr)
            self.assertEqual(status_file.read_text().strip(), '37')
            # Request file consumed once and cleaned up on non-zero exit.
            self.assertFalse(relaunch_file.exists())
            # No empty cleanup log line when there are no leftovers.
            self.assertNotIn('ending what Wine left running', r.stderr)
            runs = [eval(line) for line in argv_log.read_text().splitlines()]
            self.assertEqual(len(runs), 2)
            self.assertEqual(runs[0][0], ['larp.exe', 'run', 'initial.exe', '--', '-skipToIIS'])
            self.assertEqual(runs[0][1], str(relaunch_file))
            self.assertIsNone(runs[0][2])
            self.assertEqual(runs[1][0], ['larp.exe', 'run', 'alt.exe', '--execute', '--', '-flag', 'two words'])
            self.assertEqual(runs[1][1], str(relaunch_file))
            self.assertEqual(runs[1][2], r'Z:\game dir\sub')

    def test_gamescope_session_kills_term_resistant_grandchild(self):
        with tempfile.TemporaryDirectory(dir=ROOT / 'cache/build-work', prefix='gs-grandchild-') as folder:
            d = Path(folder)
            pid_file = d / 'grandchild.pid'
            status_file = d / 'exit-status'
            spawner = d / 'spawn-grandchild.py'
            spawner.write_text(f"""#!{sys.executable}
import os, signal, subprocess, sys, time
from pathlib import Path
# Spawn a child that spawns a TERM-ignoring grandchild and stays alive (ignoring
# TERM itself only for 0.05s or exiting on TERM so the grandchild is reparented).
child_code = '''
import signal, subprocess, sys, time
from pathlib import Path
gc_code = "import signal, time; signal.signal(signal.SIGTERM, signal.SIG_IGN); time.sleep(30)"
gc = subprocess.Popen([sys.executable, "-c", gc_code])
Path(sys.argv[1]).write_text(str(gc.pid))
time.sleep(30)
'''
p = subprocess.Popen([sys.executable, '-c', child_code, {str(pid_file)!r}], start_new_session=True)
deadline = time.monotonic() + 3.0
while not Path({str(pid_file)!r}).exists() and time.monotonic() < deadline:
    time.sleep(0.02)
sys.exit(0)
""")
            spawner.chmod(0o755)
            cmd = [
                'bash', str(ROOT / 'gamescope-session.sh'),
                '--status-file', str(status_file),
                '--',
                str(spawner),
            ]
            r = self._run_under_fake_reaper(
                'gamescopereaper', cmd,
                env={'GAMESCOPE_SESSION_GRACE_MS': '150', 'GAMESCOPE_SESSION_KILL_MS': '200'},
                mask_status=False,
            )
            self.assertEqual(r.returncode, 0, r.stderr)
            self.assertEqual(status_file.read_text().strip(), '0')
            self.assertIn('gamescope-session: ending what Wine left running:', r.stderr)
            gc_pid = int(pid_file.read_text().strip())
            # Give kernel a brief moment to finish reaping after SIGKILL.
            for _ in range(20):
                try:
                    os.kill(gc_pid, 0)
                    time.sleep(0.05)
                except ProcessLookupError:
                    break
            with self.assertRaises(ProcessLookupError):
                os.kill(gc_pid, 0)

    def test_gamescope_session_falls_back_when_pidfd_raises_enosys(self):
        with tempfile.TemporaryDirectory(dir=ROOT / 'cache/build-work', prefix='gs-enosys-') as folder:
            d = Path(folder)
            pid_file = d / 'orphan.pid'
            # Fake python3 wrapper that injects a sitecustomize making pidfd_open raise ENOSYS.
            shim_dir = d / 'shim'
            shim_dir.mkdir()
            (shim_dir / 'sitecustomize.py').write_text(
                'import errno, os\n'
                'def _no_pidfd(*a, **kw): raise OSError(errno.ENOSYS, "Function not implemented")\n'
                'os.pidfd_open = _no_pidfd\n'
            )
            spawner = d / 'spawn-orphan.sh'
            spawner.write_text(f'#!/usr/bin/env bash\nsleep 30 &\necho $! > {str(pid_file)!r}\nexit 0\n')
            spawner.chmod(0o755)
            cmd = ['bash', str(ROOT / 'gamescope-session.sh'), '--', str(spawner)]
            r = self._run_under_fake_reaper(
                'gamescopereaper', cmd,
                env={
                    'PYTHONPATH': str(shim_dir),
                    'GAMESCOPE_SESSION_GRACE_MS': '150',
                    'GAMESCOPE_SESSION_KILL_MS': '150',
                },
                mask_status=False,
            )
            self.assertEqual(r.returncode, 0, r.stderr)
            self.assertIn('gamescope-session: ending what Wine left running:', r.stderr)
            orphan_pid = int(pid_file.read_text().strip())
            for _ in range(20):
                try:
                    os.kill(orphan_pid, 0)
                    time.sleep(0.05)
                except ProcessLookupError:
                    break
            with self.assertRaises(ProcessLookupError):
                os.kill(orphan_pid, 0)

    def test_gamescope_session_skips_cleanup_when_parent_not_gamescopereaper(self):
        with tempfile.TemporaryDirectory(dir=ROOT / 'cache/build-work', prefix='gs-mismatch-') as folder:
            d = Path(folder)
            sib_pid_file = d / 'sibling.pid'
            driver = f"""
import ctypes, os, subprocess, sys, time
from pathlib import Path
PR_SET_NAME = 15
PR_SET_CHILD_SUBREAPER = 36
libc = ctypes.CDLL(None, use_errno=True)
libc.prctl(PR_SET_NAME, ctypes.c_char_p(b'notgamescope\\x00'), 0, 0, 0)
libc.prctl(PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0)
sib = subprocess.Popen([sys.executable, '-c', 'import time; time.sleep(30)'])
Path({str(sib_pid_file)!r}).write_text(str(sib.pid))
try:
    p = subprocess.Popen(['bash', {str(ROOT / 'gamescope-session.sh')!r}, 'true'])
    rc = p.wait()
    alive = sib.poll() is None
    print(f'rc={{rc}} alive={{alive}}')
finally:
    sib.kill()
    sib.wait()
"""
            env = {
                'PATH': os.environ['PATH'], 'HOME': os.environ['HOME'], 'LANG': 'C.UTF-8',
                'GAMESCOPE_SESSION_GRACE_MS': '100', 'GAMESCOPE_SESSION_KILL_MS': '100',
            }
            r = subprocess.run([sys.executable, '-c', driver], env=env, text=True, capture_output=True, timeout=15)
            self.assertEqual(r.returncode, 0, r.stderr)
            self.assertEqual(r.stdout.strip(), 'rc=0 alive=True')
            self.assertNotIn('ending what Wine left running', r.stderr)

    def test_gamescope_exit_status_helper_distinguishes_ok_missing_and_malformed(self):
        with tempfile.TemporaryDirectory(dir=ROOT / 'cache/build-work', prefix='gs-status-') as folder:
            cases = [
                (0, None, '0|missing|'),
                (134, None, '134|missing|'),
                (0, b'0\n', '0|ok|0'),
                (134, b'0\n', '134|ok|0'),
                (0, b'37\n', '37|ok|37'),
                (0, b'37\r\n', '37|ok|37'),
                # Non-zero gamescope status (134) must NOT be replaced by Wine status (37).
                (134, b'37\n', '134|ok|37'),
                (0, b'', '0|malformed|'),
                (0, b'abc\n', '0|malformed|'),
                (0, b'256\n', '0|malformed|'),
                # 64-bit integer wrap (2^64 + 37) and embedded NUL must be rejected.
                (0, b'18446744073709551653\n', '0|malformed|'),
                (0, b'37\x00junk\n', '0|malformed|'),
                (0, b'0\nextra\n', '0|malformed|'),
            ]
            for gs_rc, content, expected in cases:
                with self.subTest(gs_rc=gs_rc, content=content):
                    path = Path(folder) / 'status'
                    if content is None:
                        path.unlink(missing_ok=True)
                    else:
                        path.write_bytes(content)
                    out = self.bash(
                        'larp_gamescope_exit_status "$1" "$2"; printf "%s|%s|%s" "$REPLY" "$GAMESCOPE_EXIT_STATE" "$GAMESCOPE_WINE_RC"',
                        args=[str(gs_rc), str(path)],
                    )
                    self.assertEqual(out, expected)

    def _make_fake_launcher_root(self, folder, include_gamescope_session=True, fake_wine_body=None, fake_gamescope_body=None):
        import shutil
        root = Path(folder) / 'root'
        root.mkdir()
        for name in ('start.sh', 'launch-linux.sh', 'launcher-options.sh'):
            shutil.copy2(ROOT / name, root / name)
        if include_gamescope_session:
            shutil.copy2(ROOT / 'gamescope-session.sh', root / 'gamescope-session.sh')
        pe64 = b'MZ' + b'\x00' * 58 + b'\x40\x00\x00\x00PE\x00\x00\x64\x86'
        # Fake game_dir
        game = root / 'game'
        game.mkdir()
        (game / 'game_scarlett_master.exe').write_bytes(pe64)
        # Fake bin + vkd3d
        bin_dir = root / 'bin'
        bin_dir.mkdir()
        (bin_dir / 'larp.exe').write_bytes(pe64)
        (bin_dir / 'larp-probe.exe').write_bytes(pe64)
        for dll in ('SDL3.dll', 'd3dcompiler_47.dll', 'msvcp140.dll', 'vcruntime140.dll'):
            (bin_dir / dll).write_bytes(pe64)
        # Fake Proton
        proton = root / 'proton'
        pbin = proton / 'files' / 'bin'
        pbin.mkdir(parents=True)
        # Pre-seeded prefix so launch-linux.sh skips wineboot/setup
        sys32 = root / 'prefix' / 'drive_c' / 'windows' / 'system32'
        sys32.mkdir(parents=True)
        (root / 'prefix' / 'system.reg').write_text('WINE REGISTRY Version 2\n')
        (root / 'prefix' / '.larp-proton-runner').write_text(f'{proton.resolve()}|\n')
        (sys32 / 'kernel32.dll').write_bytes(pe64)
        (sys32 / 'd3dcompiler_47.dll').write_bytes(pe64)
        (proton / 'files' / 'lib' / 'wine' / 'x86_64-unix').mkdir(parents=True)
        (proton / 'files' / 'lib' / 'wine' / 'x86_64-unix' / 'winewayland.so').write_bytes(b'')
        dxvk = proton / 'files' / 'lib' / 'wine' / 'dxvk' / 'x86_64-windows'
        dxvk.mkdir(parents=True)
        (dxvk / 'dxgi.dll').write_bytes(pe64)
        vkd3d = proton / 'files' / 'lib' / 'wine' / 'vkd3d-proton' / 'x86_64-windows'
        vkd3d.mkdir(parents=True)
        for dll in ('d3d12.dll', 'd3d12core.dll'):
            (vkd3d / dll).write_bytes(pe64)
        (pbin / 'wineserver').write_text('#!/usr/bin/env bash\nexit 0\n')
        (pbin / 'wineserver').chmod(0o755)
        wine = pbin / 'wine'
        wine.write_text(fake_wine_body or f'#!{sys.executable}\nimport sys\nsys.exit(0)\n')
        wine.chmod(0o755)
        # Fake tools bin on PATH
        tools = root / 'fake-bin'
        tools.mkdir()
        xrandr = tools / 'xrandr'
        xrandr.write_text('#!/usr/bin/env bash\ncat <<EOF\nDP-1 connected primary 3440x1440+0+0\n   3440x1440     165.00*+\nEOF\n')
        xrandr.chmod(0o755)
        if fake_gamescope_body is not None:
            gs = tools / 'gamescope'
            gs.write_text(fake_gamescope_body)
            gs.chmod(0o755)
        return root, game, proton, tools

    def test_launcher_gamescope_status_propagation_and_f10_restart_cleanup(self):
        # Fake gamescope runs everything after `--` under a fake gamescopereaper
        # and ALWAYS returns 0 (just like real gamescope/gamescopereaper).
        fake_gs_run = f"""#!{sys.executable}
import ctypes, subprocess, sys
idx = sys.argv.index('--')
cmd = sys.argv[idx + 1:]
libc = ctypes.CDLL(None, use_errno=True)
libc.prctl(15, ctypes.c_char_p(b'gamescopereaper\\x00'), 0, 0, 0)
libc.prctl(36, 1, 0, 0, 0)
subprocess.run(cmd)
sys.exit(0)
"""
        # 1. Non-zero Wine crash (37) must propagate even though gamescope exits 0.
        with tempfile.TemporaryDirectory(dir=ROOT / 'cache/build-work', prefix='gs-crash-') as folder:
            root, game, proton, tools = self._make_fake_launcher_root(
                folder,
                fake_wine_body=f'#!{sys.executable}\nimport sys\nprint("simulated crash")\nsys.exit(37)\n',
                fake_gamescope_body=fake_gs_run,
            )
            env = {
                'PATH': f'{tools}:{os.environ["PATH"]}', 'HOME': os.environ['HOME'], 'LANG': 'C.UTF-8',
                'GAME_DIR': str(game), 'PROTON': str(proton), 'VKD3D_DIR': 'proton',
                'LARP_NO_NETNS': '1', 'GAMESCOPE': '1',
                'GAMESCOPE_SESSION_GRACE_MS': '50', 'GAMESCOPE_SESSION_KILL_MS': '50',
            }
            r = subprocess.run(['bash', str(root / 'launch-linux.sh')], env=env, text=True, capture_output=True, timeout=15)
            self.assertEqual(r.returncode, 37, r.stderr)
            self.assertIn('ERROR: larp.exe exited with code 37', r.stderr)
            self.assertEqual(list((root / 'cache').glob('gamescope-session.*')), [])

        # 2. Missing status record vs malformed status record.
        for mode, gs_body, expect_state in [
            ('missing', f'#!{sys.executable}\nimport sys\nsys.exit(0)\n', 'missing'),
            ('malformed', f"""#!{sys.executable}
import sys
from pathlib import Path
i = sys.argv.index('--status-file')
Path(sys.argv[i + 1]).write_text('not-a-code\\n')
sys.exit(0)
""", 'malformed'),
        ]:
            with self.subTest(mode=mode):
                with tempfile.TemporaryDirectory(dir=ROOT / 'cache/build-work', prefix=f'gs-{mode}-') as folder:
                    root, game, proton, tools = self._make_fake_launcher_root(folder, fake_gamescope_body=gs_body)
                    env = {
                        'PATH': f'{tools}:{os.environ["PATH"]}', 'HOME': os.environ['HOME'], 'LANG': 'C.UTF-8',
                        'GAME_DIR': str(game), 'PROTON': str(proton), 'VKD3D_DIR': 'proton',
                        'LARP_NO_NETNS': '1', 'GAMESCOPE': '1',
                    }
                    r = subprocess.run(['bash', str(root / 'launch-linux.sh')], env=env, text=True, capture_output=True, timeout=15)
                    self.assertEqual(r.returncode, 0, r.stderr)
                    self.assertIn(f'with {expect_state} Wine exit status record', r.stderr)
                    log_text = (root / 'logs' / 'play.log').read_text()
                    self.assertIn(f'gamescope_exit_state={expect_state}', log_text)
                    self.assertEqual(list((root / 'cache').glob('gamescope-session.*')), [])

        # 3. F10 restart cleans up the run-1 session directory BEFORE exec.
        with tempfile.TemporaryDirectory(dir=ROOT / 'cache/build-work', prefix='gs-f10-restart-') as folder:
            root, game, proton, tools = self._make_fake_launcher_root(
                folder,
                fake_wine_body=f"""#!{sys.executable}
import os, sys
from pathlib import Path
cache = Path({str(Path(folder) / 'root' / 'cache')!r})
seen = cache / 'seen-runs.log'
run_no = len(seen.read_text().splitlines()) if seen.exists() else 0
dirs = sorted(p.name for p in cache.glob('gamescope-session.*'))
with seen.open('a') as f:
    f.write(f'{{run_no}}|{{",".join(dirs)}}\\n')
if run_no == 0:
    req = os.environ['LARP_RESTART_FILE']
    # Convert Z:\\... back to Linux path
    linux_req = req[2:].replace('\\\\', '/')
    Path(linux_req).write_text('restart\\n')
sys.exit(0)
""",
                fake_gamescope_body=fake_gs_run,
            )
            env = {
                'PATH': f'{tools}:{os.environ["PATH"]}', 'HOME': os.environ['HOME'], 'LANG': 'C.UTF-8',
                'GAME_DIR': str(game), 'PROTON': str(proton), 'VKD3D_DIR': 'proton',
                'LARP_NO_NETNS': '1', 'GAMESCOPE': '1',
                'GAMESCOPE_SESSION_GRACE_MS': '50', 'GAMESCOPE_SESSION_KILL_MS': '50',
            }
            r = subprocess.run(['bash', str(root / 'launch-linux.sh')], env=env, text=True, capture_output=True, timeout=15)
            self.assertEqual(r.returncode, 0, r.stderr)
            rows = (root / 'cache' / 'seen-runs.log').read_text().splitlines()
            self.assertEqual(len(rows), 2)
            # Run 2 must see ONLY its own single session dir (run 1's was removed before exec).
            self.assertEqual(len(rows[0].split('|')[1].split(',')), 1)
            self.assertEqual(len(rows[1].split('|')[1].split(',')), 1)
            self.assertNotEqual(rows[0].split('|')[1], rows[1].split('|')[1])
            self.assertEqual(list((root / 'cache').glob('gamescope-session.*')), [])

    def test_warm_obeys_launcher_safe_mode(self):
        with tempfile.TemporaryDirectory(dir=ROOT / 'cache/build-work', prefix='warm-safe-') as folder:
            fake_wine = '''#!/usr/bin/env bash
if [ "$2" = warm ]; then echo "warm-safe=${LARP_SAFE_MODE:-0}"; fi
'''
            root, game, proton, tools = self._make_fake_launcher_root(folder, fake_wine_body=fake_wine)
            env = {
                'PATH': f'{tools}:{os.environ["PATH"]}', 'HOME': os.environ['HOME'], 'LANG': 'C.UTF-8',
                'GAME_DIR': str(game), 'PROTON': str(proton), 'VKD3D_DIR': 'proton', 'LARP_NO_NETNS': '1',
            }
            for args, expected in [(['warm'], '0'), (['--safe', 'warm'], '1')]:
                r = subprocess.run(['bash', str(root / 'launch-linux.sh'), *args],
                                   env=env, text=True, capture_output=True, timeout=15)
                self.assertEqual(r.returncode, 0, r.stderr)
                self.assertIn(f'warm-safe={expected}', r.stdout)

    def test_start_probe_ignores_gamescope_and_preserves_wayland_and_resolution(self):
        with tempfile.TemporaryDirectory(dir=ROOT / 'cache/build-work', prefix='gs-probe-') as folder:
            record = Path(folder) / 'probe-record.txt'
            fake_wine = f"""#!{sys.executable}
import json, os, sys
from pathlib import Path
Path({str(record)!r}).write_text(json.dumps({{
    'argv': sys.argv[1:],
    'WINE_GRAPHICS_DRIVER': os.environ.get('WINE_GRAPHICS_DRIVER'),
    'WINEDLLOVERRIDES': os.environ.get('WINEDLLOVERRIDES'),
    'LARP_RESOLUTION': os.environ.get('LARP_RESOLUTION'),
    'LARP_RELAUNCH_ARGS_FILE': os.environ.get('LARP_RELAUNCH_ARGS_FILE'),
}}))
sys.exit(0)
"""
            # Explicitly omit gamescope-session.sh AND provide no `gamescope` binary on PATH.
            root, game, proton, tools = self._make_fake_launcher_root(
                folder,
                include_gamescope_session=False,
                fake_wine_body=fake_wine,
                fake_gamescope_body=None,
            )
            (root / 'options.ini').write_text(
                f'game_dir={game}\nproton={proton}\nvkd3d_dir=proton\n'
                'gamescope=1\ngamescope_resolution=1280x720\n'
            )
            # Restrict PATH so any real system gamescope is unreachable.
            clean_bin = Path(folder) / 'clean-bin'
            clean_bin.mkdir()
            for tool in ('bash', 'awk', 'sed', 'grep', 'tr', 'wc', 'tail', 'tee', 'date', 'ln', 'rm', 'mkdir', 'cp', 'mv', 'cmp', 'od', 'flock', 'sha256sum', 'install', 'cat', 'basename', 'dirname', 'realpath', 'sort', 'cut', 'head', 'uname', 'mktemp', 'env', 'id', 'printf', 'chmod', 'ls', 'stat', 'find', 'readlink'):
                found = subprocess.run(['which', tool], capture_output=True, text=True).stdout.strip()
                if found:
                    (clean_bin / tool).symlink_to(found)
            env = {
                'PATH': f'{tools}:{clean_bin}', 'HOME': os.environ['HOME'], 'LANG': 'C.UTF-8',
                'LARP_NO_NETNS': '1', 'WAYLAND': '1', 'WAYLAND_DISPLAY': 'wayland-0',
                'RESOLUTION': '2560x1440',
            }
            r = subprocess.run(['bash', str(root / 'start.sh'), 'probe', 'dxgi'], env=env, text=True, capture_output=True, timeout=15)
            self.assertEqual(r.returncode, 0, r.stderr)
            self.assertNotIn('WAYLAND=1 is ignored with gamescope=1', r.stderr)
            import json
            got = json.loads(record.read_text())
            self.assertEqual(got['argv'], [str(root / 'bin' / 'larp-probe.exe'), 'dxgi'])
            self.assertEqual(got['WINE_GRAPHICS_DRIVER'], 'wayland')
            self.assertIn('winewayland.drv=b', got['WINEDLLOVERRIDES'])
            self.assertEqual(got['LARP_RESOLUTION'], '2560x1440')
            self.assertIsNone(got['LARP_RELAUNCH_ARGS_FILE'])

    def test_launcher_warns_when_fsr_loader_missing_only_when_fsr_relevant(self):
        cases = [
            ('missing_default', False, {}, True),
            ('missing_fsr_explicit', False, {'UPSCALER': 'fsr'}, True),
            ('present_default', True, {}, False),
            ('missing_dlss_explicit', False, {'UPSCALER': 'dlss'}, False),
            ('missing_off_explicit', False, {'UPSCALER': 'off'}, False),
            ('missing_xess_explicit', False, {'UPSCALER': 'xess'}, False),
        ]
        for name, with_fsr, extra_env, expect_warn in cases:
            with self.subTest(case=name):
                with tempfile.TemporaryDirectory(dir=ROOT / 'cache/build-work', prefix=f'fsr-warn-{name}-') as folder:
                    root, game, proton, tools = self._make_fake_launcher_root(folder)
                    if with_fsr:
                        fsr_dir = root / 'bin' / 'fsr'
                        fsr_dir.mkdir(parents=True)
                        (fsr_dir / 'amd_fidelityfx_loader_dx12.dll').write_bytes(b'MZ')
                    env = {
                        'PATH': f'{tools}:{os.environ["PATH"]}', 'HOME': os.environ['HOME'], 'LANG': 'C.UTF-8',
                        'GAME_DIR': str(game), 'PROTON': str(proton), 'VKD3D_DIR': 'proton',
                        'LARP_NO_NETNS': '1', 'NVIDIA': '0',
                    }
                    env.update(extra_env)
                    r = subprocess.run(['bash', str(root / 'launch-linux.sh')], env=env, text=True, capture_output=True, timeout=15)
                    self.assertEqual(r.returncode, 0, r.stderr)
                    has_warn = 'warning: FSR is off:' in r.stderr
                    self.assertEqual(has_warn, expect_warn, r.stderr)

    def test_barrier_pfp_sync_forwarding_and_safe_mode(self):
        source = (ROOT / 'launch-linux.sh').read_text()
        start = source.index('# Save supported user overrides before cleaning inherited LARP_* variables')
        end = source.index('if [ -n "$USER_HEAP_FIRST_LANE" ]', start)
        snippet = (
            'win_path() { printf "%s" "$1"; }; HERE=/example; BIN=/example/bin; '
            'OPT_FRAME_RATE=""; OPT_OWNED_DURABLES=""; '
            + source[start:end]
            + '\nprintf "<%s>\n" "${LARP_BARRIER_PFP_SYNC-unset}"'
        )
        for env_in, expected in (
            ({}, '<unset>'),
            ({'BARRIER_PFP_SYNC': '1'}, '<1>'),
            ({'LARP_BARRIER_PFP_SYNC': '1'}, '<1>'),
            ({'BARRIER_PFP_SYNC': '0', 'LARP_BARRIER_PFP_SYNC': '1'}, '<0>'),
            ({'BARRIER_PFP_SYNC': 'true'}, '<unset>'),
            ({'LARP_BARRIER_PFP_SYNC': 'yes'}, '<unset>'),
        ):
            with self.subTest(env_in=env_in):
                env = {'PATH': os.environ['PATH'], **env_in}
                r = subprocess.run(['bash', '-euo', 'pipefail', '-c', snippet], env=env, text=True, capture_output=True)
                self.assertEqual(r.returncode, 0, r.stderr)
                self.assertEqual(r.stdout.strip(), expected)
        # Safe mode must clear the short aliases, RDNA2_MESA_FIX, Vulkan loader filters,
        # and LARP_BARRIER_PFP_SYNC, while ignoring internal LARP_F10_RESTARTED.
        r = self.launcher(
            ['--safe'],
            'game_dir=/games/title\n',
            {
                'BARRIER_PFP_SYNC': '1',
                'LARP_BARRIER_PFP_SYNC': '1',
                'RDNA2_MESA_FIX': 'patch',
                'VK_ADD_DRIVER_FILES': '/tmp/extra.json',
                'VK_LOADER_DRIVERS_SELECT': 'radeon*',
                'LARP_F10_RESTARTED': '1',
            },
        )
        self.assertEqual(r.returncode, 0, r.stderr)
        lines = r.stdout.splitlines()
        self.assertIn('SAFE_MODE_NOT_USED=BARRIER_PFP_SYNC=1', lines)
        self.assertIn('SAFE_MODE_NOT_USED=LARP_BARRIER_PFP_SYNC=1', lines)
        self.assertIn('SAFE_MODE_NOT_USED=RDNA2_MESA_FIX=patch', lines)
        self.assertIn('SAFE_MODE_NOT_USED=VK_ADD_DRIVER_FILES=/tmp/extra.json', lines)
        self.assertIn('SAFE_MODE_NOT_USED=VK_LOADER_DRIVERS_SELECT=radeon*', lines)
        self.assertNotIn('SAFE_MODE_NOT_USED=LARP_F10_RESTARTED=1', lines)

    def test_rdna2_rt_note_is_scoped_and_hidden_by_zero(self):
        source = (ROOT / 'launch-linux.sh').read_text()
        start = source.index('# On an RDNA2 card with RT_COPY_SRV neither chosen nor declined:')
        end = source.index('# On an RDNA2 card with unpatched Mesa 26.3+ RADV:', start)
        block = source[start:end]
        for rt_val, expect_rt in (('', True), ('0', False), ('1', False)):
            with self.subTest(rt=rt_val):
                script = (
                    'NVIDIA_ON=0; MESA_SELECT=""; LOG=/dev/null; '
                    'has_rdna2_gpu() { return 0; }; '
                    f'USER_RT_COPY_SRV="{rt_val}";\n'
                    + block
                )
                r = subprocess.run(['bash', '-euo', 'pipefail', '-c', script], stdin=subprocess.DEVNULL, text=True, capture_output=True)
                self.assertEqual(r.returncode, 0, r.stderr)
                lines = [l for l in r.stderr.splitlines() if l.strip()]
                if not expect_rt:
                    self.assertEqual(lines, [])
                else:
                    self.assertEqual(len(lines), 1, lines)
                    self.assertIn('RT_COPY_SRV=1', lines[0])
                    self.assertNotIn('major graphical issues', lines[0])

    def test_vkd3d_config_default_depends_on_nvidia(self):
        source = (ROOT / 'launch-linux.sh').read_text()
        start = source.index('# no_descriptor_heap avoids a black screen')
        end = source.index("# vkd3d-proton reports the card's own wave widths", start)
        block = source[start:end]
        with tempfile.TemporaryDirectory() as sysdir:
            pci = Path(sysdir) / 'pci'
            (pci / '0000:03:00.0').mkdir(parents=True)
            (pci / '0000:03:00.0' / 'vendor').write_text('0x1002\n')
            (pci / '0000:01:00.0').mkdir(parents=True)
            (pci / '0000:01:00.0' / 'vendor').write_text('0x10de\n')
            drm_nv_boot = Path(sysdir) / 'drm_nv_boot'
            (drm_nv_boot / 'card0' / 'device').mkdir(parents=True)
            (drm_nv_boot / 'card0' / 'device' / 'boot_vga').write_text('1\n')
            (drm_nv_boot / 'card0' / 'device' / 'vendor').write_text('0x10de\n')
            (drm_nv_boot / 'card1' / 'device').mkdir(parents=True)
            (drm_nv_boot / 'card1' / 'device' / 'boot_vga').write_text('0\n')
            (drm_nv_boot / 'card1' / 'device' / 'vendor').write_text('0x1002\n')
            drm_amd_boot = Path(sysdir) / 'drm_amd_boot'
            (drm_amd_boot / 'card0' / 'device').mkdir(parents=True)
            (drm_amd_boot / 'card0' / 'device' / 'boot_vga').write_text('1\n')
            (drm_amd_boot / 'card0' / 'device' / 'vendor').write_text('0x1002\n')
            (drm_amd_boot / 'card1' / 'device').mkdir(parents=True)
            (drm_amd_boot / 'card1' / 'device' / 'boot_vga').write_text('0\n')
            (drm_amd_boot / 'card1' / 'device' / 'vendor').write_text('0x10de\n')
            cases = [
                ('amd-fault', '0', {'VKD3D_CONFIG': 'fault'}, 'fault'),
                ('amd-default', '0', {}, 'dxr11,no_descriptor_heap'),
                ('nvidia-default', '1', {}, 'dxr11'),
                ('explicit-override-amd', '0', {'VKD3D_CONFIG': 'dxr11,fault'}, 'dxr11,fault'),
                ('explicit-override-nvidia', '1', {'VKD3D_CONFIG': 'dxr11,no_descriptor_heap,fault'}, 'dxr11,no_descriptor_heap,fault'),
                ('hybrid-filter-amd-with-nv-driver', '1', {'VKD3D_FILTER_DEVICE_NAME': 'AMD Radeon RX 9070 XT'}, 'dxr11,no_descriptor_heap'),
                ('hybrid-filter-nv-with-nvidia-0', '0', {'VKD3D_FILTER_DEVICE_NAME': 'NVIDIA GeForce RTX 5090'}, 'dxr11'),
                ('hybrid-mesa-select-nv-with-nvidia-0', '0', {'MESA_VK_DEVICE_SELECT': '10de:2684!'}, 'dxr11'),
                ('hybrid-mesa-select-amd-with-nv-driver', '1', {'MESA_VK_DEVICE_SELECT': '0x1002:744c!'}, 'dxr11,no_descriptor_heap'),
                ('hybrid-mesa-select-ignored-when-nodevice', '1', {'MESA_VK_DEVICE_SELECT': '1002:744c!', 'NODEVICE_SELECT': '1'}, 'dxr11'),
                ('hybrid-icd-radv-with-nv-driver', '1', {'VK_ICD_FILENAMES': '/usr/share/vulkan/icd.d/radeon_icd.x86_64.json'}, 'dxr11,no_descriptor_heap'),
                ('hybrid-driver-files-nv-with-nvidia-0', '0', {'VK_DRIVER_FILES': '/usr/share/vulkan/icd.d/nvidia_icd.json'}, 'dxr11'),
                ('hybrid-loader-select-radv', '1', {'VK_LOADER_DRIVERS_SELECT': '*radv*'}, 'dxr11,no_descriptor_heap'),
                ('hybrid-dri-prime-vid-amd', '1', {'DRI_PRIME': '1002:744c!'}, 'dxr11,no_descriptor_heap'),
                ('hybrid-dri-prime-vid-nv', '0', {'DRI_PRIME': '10de:2684'}, 'dxr11'),
                ('hybrid-dri-prime-pci-amd', '1', {'DRI_PRIME': 'pci-0000_03_00_0', '_VKD3D_SYS_PCI_DIR': str(pci)}, 'dxr11,no_descriptor_heap'),
                ('hybrid-dri-prime-pci-nv', '0', {'DRI_PRIME': 'pci-0000_01_00_0', '_VKD3D_SYS_PCI_DIR': str(pci)}, 'dxr11'),
                ('hybrid-dri-prime-1-nv-boot-amd-sec', '1', {'DRI_PRIME': '1', '_VKD3D_SYS_DRM_DIR': str(drm_nv_boot)}, 'dxr11,no_descriptor_heap'),
                ('hybrid-dri-prime-1-amd-boot-nv-sec', '0', {'DRI_PRIME': '1', '_VKD3D_SYS_DRM_DIR': str(drm_amd_boot)}, 'dxr11'),
                ('combined-radv-icd-beats-stale-nv-mesa-select', '1', {'VK_DRIVER_FILES': '/usr/share/vulkan/icd.d/radeon_icd.x86_64.json', 'MESA_VK_DEVICE_SELECT': '10de:2684!'}, 'dxr11,no_descriptor_heap'),
                ('combined-dri-prime-beats-mesa-select', '1', {'DRI_PRIME': '1002:744c!', 'MESA_VK_DEVICE_SELECT': '10de:2684!'}, 'dxr11,no_descriptor_heap'),
                ('ambiguous-filter-5090-keeps-nvidia', '1', {'VKD3D_FILTER_DEVICE_NAME': '5090'}, 'dxr11'),
                ('nodevice-select-any-value-disables-mesa', '1', {'MESA_VK_DEVICE_SELECT': '1002:744c!', 'NODEVICE_SELECT': 'true'}, 'dxr11'),
            ]
            for name, nvidia_on, extra_env, expected in cases:
                with self.subTest(name=name):
                    env = {'PATH': os.environ['PATH']}
                    env.update(extra_env)
                    script = f'NVIDIA_ON={nvidia_on}\n' + block + '\nprintf "%s\\n" "$VKD3D_CONFIG"\n'
                    r = subprocess.run(['bash', '-euo', 'pipefail', '-c', script], env=env, text=True, capture_output=True)
                    self.assertEqual(r.returncode, 0, r.stderr)
                    self.assertEqual(r.stdout.strip(), expected)

                    if name in ('amd-fault', 'explicit-override-amd'):
                        self.assertIn('omits no_descriptor_heap', r.stderr)
                    if name in ('amd-default', 'nvidia-default'):
                        self.assertEqual(r.stderr, '')

    def test_device_removal_context_survives_repeated_errors(self):
        source = (ROOT / 'launch-linux.sh').read_text()
        start = source.index('key_error_lines() {')
        block = source[start:source.index('\n}', start) + 2]
        lines = ['INFO ok', 'ERROR larp_gpu::host: device removal: submission 42', 'panic in render']
        lines += [f'2026-12-11T12:50:{i:02}.123Z ERROR vr -4' for i in range(50)]
        def summarize(log):
            result = subprocess.run(['bash', '-ec', block + '\nkey_error_lines'],
                                    input='\n'.join(log), capture_output=True, text=True, check=True)
            return result.stdout.splitlines()
        self.assertEqual(summarize(lines), [lines[1], lines[2], lines[3]])
        mixed = summarize(lines + [f'ERROR {i}' for i in range(30)])
        self.assertEqual(len(mixed), 10)
        self.assertIn(lines[1], mixed)
        self.assertEqual(mixed[-1], 'ERROR 29')

    def test_perf_overlay_modes(self):
        for raw, expected in [('0', '0'), ('off', '0'), ('1', '1'), ('true', '1'), ('bar', 'bar'), ('compact', 'compact'), ('STANDARD', 'standard'), ('Full', 'full')]:
            with self.subTest(raw=raw):
                with tempfile.TemporaryDirectory(dir=ROOT / 'cache/build-work', prefix='options-test-') as folder:
                    cfg = Path(folder) / 'options.ini'
                    cfg.write_text(f'perf_overlay={raw}\n')
                    command = 'source "$1/launcher-options.sh"; HERE="$1"; larp_read_options "$2"; larp_validate_options; printf "%s" "$LARP_PERF_OVERLAY"'
                    r = subprocess.run(['bash', '-euo', 'pipefail', '-c', command, 'test', str(ROOT), str(cfg)], env={'PATH': os.environ['PATH'], 'HOME': os.environ['HOME']}, text=True, capture_output=True)
                    self.assertEqual((r.returncode, r.stdout), (0, expected), r.stderr)
        r, _ = self.run_options('perf_overlay=invalid\n')
        self.assertNotEqual(r.returncode, 0)

if __name__=='__main__': unittest.main()
