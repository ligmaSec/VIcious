/* SDL gamepad enumeration only; never sends rumble or changes controller settings. */
#include <stdio.h>
#include <stdint.h>
#include <stdbool.h>
#include <stdlib.h>
#ifdef _WIN32
#include <windows.h>
static void *library(void){wchar_t p[32768];DWORD n=GetEnvironmentVariableW(L"CONTROLLER_SDL_DLL",p,32768);if(!n||n>=32768)return NULL;return (void*)LoadLibraryW(p);}
static void *symbol(void*m,const char*n){return (void*)GetProcAddress((HMODULE)m,n);}
static void pause_events(void){Sleep(1000);}
#else
#include <dlfcn.h>
#include <unistd.h>
static void *library(void){return dlopen("libSDL3.so.0",RTLD_NOW|RTLD_LOCAL);}
static void *symbol(void*m,const char*n){return dlsym(m,n);}
static void pause_events(void){sleep(1);}
#endif
#define FN(name,ret,args) ret (*name) args=(ret (*) args)symbol(module,#name);if(!name){printf("missing %s\n",#name);return 1;}
int main(void){
 void *module=library();if(!module){puts("SDL library did not load");return 1;}
 FN(SDL_SetMainReady,void,(void));FN(SDL_Init,bool,(uint32_t));FN(SDL_GetError,const char*,(void));FN(SDL_GetGamepads,uint32_t*,(int*));FN(SDL_OpenGamepad,void*,(uint32_t));FN(SDL_GetGamepadName,const char*,(void*));FN(SDL_GetGamepadVendor,uint16_t,(void*));FN(SDL_GetGamepadProduct,uint16_t,(void*));FN(SDL_GetGamepadProperties,uint32_t,(void*));FN(SDL_GetBooleanProperty,bool,(uint32_t,const char*,bool));FN(SDL_CloseGamepad,void,(void*));FN(SDL_free,void,(void*));FN(SDL_Quit,void,(void));FN(SDL_PumpEvents,void,(void));FN(SDL_GetVersion,int,(void));
 SDL_SetMainReady();if(!SDL_Init(0x2000)){printf("SDL_Init failed: %s\n",SDL_GetError());return 1;}pause_events();SDL_PumpEvents();int count=0;uint32_t*ids=SDL_GetGamepads(&count);printf("SDL version=%d gamepads=%d\n",SDL_GetVersion(),count);
 for(int i=0;i<count;i++){void*g=SDL_OpenGamepad(ids[i]);if(!g){printf("open failed: %s\n",SDL_GetError());continue;}uint32_t props=SDL_GetGamepadProperties(g);printf("Gamepad: %s VID:PID=%04x:%04x rumble=%d trigger_rumble=%d\n",SDL_GetGamepadName(g),SDL_GetGamepadVendor(g),SDL_GetGamepadProduct(g),SDL_GetBooleanProperty(props,"SDL.joystick.cap.rumble",false),SDL_GetBooleanProperty(props,"SDL.joystick.cap.trigger_rumble",false));SDL_CloseGamepad(g);}
 SDL_free(ids);SDL_Quit();puts("Enumeration complete; no rumble sent");return 0;
}
