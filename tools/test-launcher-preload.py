#!/usr/bin/env python3
import os
from pathlib import Path
import subprocess
import unittest
ROOT=Path(__file__).resolve().parents[1]
class PreloadTests(unittest.TestCase):
    def clean(self,value,child=None):
        env={k:v for k,v in os.environ.items() if k!='LD_PRELOAD'}
        script='source "$1/launcher-preload.sh"; LD_PRELOAD=$2; export LD_PRELOAD; larp_strip_steam_overlay; '
        if child:script+='exec "$3"'
        else:script+='printf "%s" "${LD_PRELOAD-unset}"'
        return subprocess.run(['bash','-eu','-c',script,'test',str(ROOT),value,*([child] if child else [])],env=env,capture_output=True,text=True)
    def test_both_architectures_removed(self):
        r=self.clean('/Steam/steamrt32/gameoverlayrenderer.so:/Steam/steamrt64/gameoverlayrenderer.so');self.assertEqual(r.returncode,0);self.assertEqual(r.stdout,'unset')
    def test_other_libraries_preserved(self):
        r=self.clean('libgamemodeauto.so.0:/Steam/steamrt32/gameoverlayrenderer.so libMangoHud.so:libm.so.6');self.assertEqual(r.stdout,'libgamemodeauto.so.0:libMangoHud.so:libm.so.6')
    def test_unrelated_name_unchanged(self):
        r=self.clean('/custom/mygameoverlayrenderer.so:libm.so.6');self.assertEqual(r.stdout,'/custom/mygameoverlayrenderer.so:libm.so.6');self.assertEqual(r.stderr,'')
    def test_native_child_has_no_loader_warning(self):
        steam=Path.home()/'.local/share/Steam'
        value=f'{steam}/steamrt32/gameoverlayrenderer.so:{steam}/steamrt64/gameoverlayrenderer.so:libm.so.6'
        r=self.clean(value,'/usr/bin/true');self.assertEqual(r.returncode,0,r.stderr);self.assertNotIn('wrong ELF class',r.stderr);self.assertNotIn('cannot be preloaded',r.stderr)
    def test_empty_value_unchanged(self):
        r=self.clean('');self.assertEqual(r.returncode,0);self.assertEqual(r.stdout,'');self.assertEqual(r.stderr,'')
if __name__=='__main__':unittest.main()
