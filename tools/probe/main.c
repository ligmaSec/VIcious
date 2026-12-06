#include <stdio.h>
#include <string.h>
#include <stdlib.h>
int probe_dxgi(void); int probe_wave(void); int probe_controller(void); int probe_fsr(void); int probe_fg(int,char**); int probe_copy(void); int probe_copy_queue(void);
static void help(void){puts("larp-probe: select one diagnostic (no game is started)\n  dxgi       DXGI adapter, D3D12 and hidden swapchain\n  wave       D3D12 wave capabilities\n  copy       64 KiB GPU roundtrip (DIRECT queue)\n  copy-queue 64 KiB GPU roundtrip (COPY queue)\n  fsr        HLSL compile and FSR provider enumeration\n  fg [401|402] [width height]  MLFG context create/query/destroy\n  controller SDL gamepad enumeration (no vibration)\n  env        show selected runtime environment\n  help       this message");}
int main(int argc,char **argv){
 if(argc<2||!strcmp(argv[1],"help")||!strcmp(argv[1],"--help")){help();return 0;}
 if(!strcmp(argv[1],"dxgi"))return probe_dxgi();
 if(!strcmp(argv[1],"wave"))return probe_wave();
 if(!strcmp(argv[1],"copy"))return probe_copy();
 if(!strcmp(argv[1],"copy-queue"))return probe_copy_queue();
 if(!strcmp(argv[1],"fsr"))return probe_fsr();
 if(!strcmp(argv[1],"controller"))return probe_controller();
 if(!strcmp(argv[1],"fg")){if(argc!=2 && argc!=3 && argc!=5){fprintf(stderr,"Usage: fg [401|402] [width height]\n");return 2;} if(argc>=3 && strcmp(argv[2],"401") && strcmp(argv[2],"402")){fprintf(stderr,"API version must be 401 or 402\n");return 2;} if(argc==5 && (atoi(argv[3])<=0 || atoi(argv[4])<=0)){fprintf(stderr,"dimensions must be positive\n");return 2;} if(argc==2){char *a[]={argv[1],"401",NULL};return probe_fg(2,a);}return probe_fg(argc-1,argv+1);}
 if(!strcmp(argv[1],"env")){const char *keys[]={"WINEPREFIX","RADV_EXPERIMENTAL","RADV_PERFTEST","VKD3D_CONFIG","VKD3D_FORCE_WAVE32","VKD3D_STRIX_HALO_UMA","DXIL_SPIRV_CONFIG","FSR4_MODEL","FSR4_UPGRADE","MLFG_UPGRADE","LARP_FSR_PATH","CONTROLLER_SDL_DLL","FSR_WATERMARK","FSR_FG_WATERMARK"};for(unsigned i=0;i<sizeof(keys)/sizeof(keys[0]);++i)printf("%s=%s\n",keys[i],getenv(keys[i])?getenv(keys[i]):"(unset)");return 0;}
 fprintf(stderr,"Unknown probe: %s\n",argv[1]);help();return 2;
}
