#include <stdio.h>
#include <stdlib.h>
#include <math.h>
#define W 640
#define H 360
#define SC 3
typedef struct{double x,y,z;}V;
static V v(double a,double b,double c){V r={a,b,c};return r;}
static V add(V a,V b){return v(a.x+b.x,a.y+b.y,a.z+b.z);}
static V mul(V a,double s){return v(a.x*s,a.y*s,a.z*s);}
static double dot(V a,V b){return a.x*b.x+a.y*b.y+a.z*b.z;}
static V cross(V a,V b){return v(a.y*b.z-a.z*b.y,a.z*b.x-a.x*b.z,a.x*b.y-a.y*b.x);}
static V norm(V a){return mul(a,1/sqrt(dot(a,a)));}
static double hash(int x,int y){unsigned n=x*374761393u+y*668265263u;n=(n^(n>>13))*1274126177u;return ((n^(n>>16))&0xffffff)/(double)0xffffff;}
static double noise(double x,double y,int per){int i=floor(x),j=floor(y);double f=x-i,g=y-j;f=f*f*(3-2*f);g=g*g*(3-2*g);
 #define P(a) ((((a)%per)+per)%per)
 return (hash(i,P(j))*(1-f)+hash(i+1,P(j))*f)*(1-g)+(hash(i,P(j+1))*(1-f)+hash(i+1,P(j+1))*f)*g;}
static double img[H][W];
int main(){
 double el=7.5*M_PI/180,dist=30,roll=-14*M_PI/180;
 V cam=v(0,dist*sin(el),-dist*cos(el));V f=norm(mul(cam,-1)),r=norm(cross(v(0,1,0),f)),u=cross(f,r);
 for(int y=0;y<H;y++)for(int x=0;x<W;x++){
  double a=(x+.5-W/2.)/H,b=-(y+.5-H/2.)/H;double a2=a*cos(roll)-b*sin(roll),b2=a*sin(roll)+b*cos(roll);
  V d=norm(add(f,add(mul(r,a2*1.02),mul(u,b2*1.02)))),p=cam;V hv=cross(p,d);double h2=dot(hv,hv),L=0,T=1;int dead=0;
  for(int i=0;i<4000;i++){double R=sqrt(dot(p,p));if(R<1.0){dead=1;break;}if(R>45)break;
   double dt=0.02*R;if(dt>.3)dt=.3;if(R<4)dt=.02;
   d=add(d,mul(p,-1.5*h2/pow(R,5)*dt));V q=add(p,mul(d,dt));
   if(p.y*q.y<0){double t=p.y/(p.y-q.y);V c=add(p,mul(add(q,mul(p,-1)),t));double rr=sqrt(dot(c,c));
    if(rr>2.7&&rr<13){double th=atan2(c.z,c.x);double sw=th/(2*M_PI)*24+6*log(rr)*1.2;
     double n=.45*noise(rr*2.6,sw,24)+.35*noise(rr*6,sw*2,48)+.2*noise(rr*13,sw*4,96);
     double vel=1/sqrt(2*(rr-1));double cosv=(-c.z*d.x+c.x*d.z)/rr/sqrt(dot(d,d));
     double dop=pow(sqrt(1-vel*vel)/(1+vel*cosv*.75),3);
     double e=fmin(1,(rr-2.7)/.5)*pow(fmax(0,(13-rr)/10.3),1.5)*pow(3.6/rr,1.1);
     double I=e*(.25+1.5*n)*dop*1.5;L+=T*I;T*=1-fmin(.85,e*1.6);}}
   p=q;}
  if(!dead&&L<.02){double s=hash(x*7+3,y*13+5);if(s>.9982)L=.35+.65*hash(x,y);}
  /* faint halo so the hole sits in space instead of on flat black */
  double rad=sqrt(a*a+b*b);L+=.05*exp(-rad*rad/.16)*(dead?0:1);
  img[y][x]=pow(1-exp(-L*1.25),.85);}
 static const int B[8][8]={{0,32,8,40,2,34,10,42},{48,16,56,24,50,18,58,26},{12,44,4,36,14,46,6,38},{60,28,52,20,62,30,54,22},{3,35,11,43,1,33,9,41},{51,19,59,27,49,17,57,25},{15,47,7,39,13,45,5,37},{63,31,55,23,61,29,53,21}};
 static const int pal[6]={10,38,84,138,192,236};
 printf("P5\n%d %d\n255\n",W*SC,H*SC);
 for(int y=0;y<H*SC;y++)for(int x=0;x<W*SC;x++){int X=x/SC,Y=y/SC;double g=img[Y][X]*5;int k=(int)g;if(g-k>(B[Y&7][X&7]+.5)/64)k++;if(k>5)k=5;putchar(pal[k]);}
}
