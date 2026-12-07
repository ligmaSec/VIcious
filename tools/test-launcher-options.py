#!/usr/bin/env python3
"""Launcher configuration regression tests. No Wine or game is started."""
import os
from pathlib import Path
import subprocess
import tempfile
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
    def test_invalid_values_are_rejected(self):
        for text in ['console=ps5','frame_rate=45','gamemode=perhaps','unknown_option=1','[unexpected]\nconsole=series-x','stream_budget=-1','FSR4_MODEL=bad']:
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
            out=self.bash(script,{'WAYLAND':'1','HDR':'on\twith tab','GAME_DIR':'/games/title','TERM':'xterm','GAMEMODE':'1','VKD3D_FORCE_WAVE32':'1'},[str(cfg)])
        self.assertEqual(out.splitlines()[:-1],['mangohud=1','radv_perftest=sam','GAMEMODE=1','HDR=on\twith tab','WAYLAND=1','--gamescope'])
        self.assertEqual(out.splitlines()[-1],'mangohud=1\tradv_perftest=sam\tGAMEMODE=1\tHDR=on with tab\tWAYLAND=1\t--gamescope')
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
            "LARP_OWNED_DURABLES LARP_DLSS_PATH LARP_FSR_PATH LARP_RESOLUTION LARP_RELAUNCHED_FROM; "
            "do printf \"%s=<%s>\\n\" \"$v\" \"${!v-unset}\"; done'"
        )
        script = ('win_path() { printf "Z:%s" "$1"; }; HERE=/example; BIN=/nonexistent; OPT_FRAME_RATE=; OPT_OWNED_DURABLES=none; '
                  + source[start:end]
                  + '\n' + check_child)
        env = {'PATH': os.environ['PATH'], 'LARP_LOG': 'debug', 'LARP_D3D12_DEBUG': '1', 'LARP_CACHE_DIR': 'C:\\stale',
               'LARP_FRAME_RATE': '30', 'LARP_OWNED_DURABLES': 'STALE1', 'LARP_DLSS_PATH': '/opt/dlss',
               'LARP_FSR_PATH': '', 'LARP_RELAUNCHED_FROM': '1234', 'RESOLUTION': '2560x1440', 'LARP_RESOLUTION': '1280x720'}
        result = subprocess.run(['bash', '-euo', 'pipefail', '-c', script], env=env, text=True, capture_output=True)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout, 'LARP_LOG=<debug>\nLARP_D3D12_DEBUG=<1>\nLARP_CACHE_DIR=<Z:/example/cache>\n'
                         'LARP_FRAME_RATE=<unset>\nLARP_OWNED_DURABLES=<none>\nLARP_DLSS_PATH=<Z:/opt/dlss>\n'
                         'LARP_FSR_PATH=<unset>\nLARP_RESOLUTION=<2560x1440>\nLARP_RELAUNCHED_FROM=<unset>\n')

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

if __name__=='__main__': unittest.main()
